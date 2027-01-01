use crate::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    rc::Rc,
    time::Duration,
};
#[derive(Clone, Copy, Debug)]
pub struct PlatformPollBudget {
    pub max_events: usize,
    pub soft_limit: Duration,
}
impl Default for PlatformPollBudget {
    fn default() -> Self {
        Self {
            max_events: 64,
            soft_limit: Duration::from_micros(500),
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct PlatformStats {
    pub polls: u64,
    pub over_budget: u64,
    pub last_poll: Duration,
    pub duplicate_callbacks: u64,
    pub stale_callbacks: u64,
    pub backpressure: u64,
}
#[derive(PartialEq, Eq)]
enum FlightKind {
    Other,
    CloudGet(String),
    CloudPut(String),
}
impl FlightKind {
    fn slot(&self) -> Option<&str> {
        match self {
            Self::CloudGet(slot) | Self::CloudPut(slot) => Some(slot),
            Self::Other => None,
        }
    }
}
#[derive(Default)]
pub(crate) struct Queues {
    capacity: usize,
    // Each accepted request owns a future completion slot. Cloud requests additionally own a slot lock.
    flights: BTreeMap<PlatformRequestId, FlightKind>,
    pub(crate) accounts: BTreeMap<String, std::sync::Arc<crate::lobby::Account>>,
    pub(crate) ingress: PlatformIngress,
    pub(crate) stats: PlatformStats,
}
impl Queues {
    pub(crate) fn has_flight(&self, id: &PlatformRequestId) -> bool {
        self.flights.contains_key(id)
    }
    pub(crate) fn full(&self) -> bool {
        self.flights.len() + self.ingress.depth() >= self.capacity
    }
    pub(crate) fn finish(
        &mut self,
        id: PlatformRequestId,
        result: Result<PlatformResponse, PlatformError>,
    ) {
        if self.flights.remove(&id).is_some() {
            self.ingress.events.push_back(StagedEvent {
                account: self
                    .accounts
                    .get(&id.provider_id)
                    .map(std::sync::Arc::downgrade),
                event: PlatformEvent::Completed(id, result),
            })
        } else {
            self.stats.duplicate_callbacks += 1
        }
    }
    fn synchronize(&mut self, provider: &str, generation: u64, adapter: &dyn PlatformAdapter) {
        if self
            .accounts
            .get(provider)
            .is_some_and(|a| a.generation == generation)
        {
            return;
        }
        self.switch(provider);
        self.accounts.insert(
            provider.to_owned(),
            std::sync::Arc::new(crate::lobby::Account {
                provider: provider.to_owned(),
                generation,
                clock: adapter.account_clock(),
            }),
        );
    }
    fn switch(&mut self, provider: &str) {
        self.accounts.remove(provider);
        self.ingress.overlays.reset(provider);
        self.ingress.validate();
        let ids: Vec<_> = self
            .flights
            .keys()
            .filter(|id| id.provider_id == provider)
            .cloned()
            .collect();
        for id in ids {
            self.finish(id, Err(PlatformError::StaleAccount))
        }
    }
}
/// Pump before frame planning, even when gameplay is paused. SDK objects never enter ECS.
pub struct PlatformHost {
    adapters: BTreeMap<String, Box<dyn PlatformAdapter>>,
    snapshot: PlatformCapabilitiesSnapshot,
    queues: Queues,
    cursor: usize,
    _main_thread: PhantomData<Rc<()>>,
}
impl Default for PlatformHost {
    fn default() -> Self {
        Self::new(256)
    }
}
impl PlatformHost {
    pub fn new(completion_capacity: usize) -> Self {
        Self {
            adapters: Default::default(),
            snapshot: Default::default(),
            queues: Queues {
                capacity: completion_capacity,
                ..Default::default()
            },
            cursor: 0,
            _main_thread: PhantomData,
        }
    }
    pub fn register(&mut self, mut adapter: Box<dyn PlatformAdapter>) -> Result<(), PlatformError> {
        let p = adapter.provider();
        if !valid_identifier(&p) {
            return Err(PlatformError::InvalidAdapter);
        }
        if self.adapters.contains_key(&p) {
            return Err(PlatformError::DuplicateProvider);
        }
        let capabilities = adapter::validate(adapter.as_mut())?;
        self.queues
            .synchronize(&p, capabilities.account_generation, adapter.as_ref());
        self.snapshot.0.insert(p.clone(), capabilities);
        self.adapters.insert(p, adapter);
        Ok(())
    }
    pub fn capabilities(&self) -> &PlatformCapabilitiesSnapshot {
        &self.snapshot
    }
    pub fn stats(&self) -> PlatformStats {
        self.queues.stats
    }
    pub fn ingress(&self) -> &PlatformIngress {
        &self.queues.ingress
    }
    pub fn in_flight(&self) -> usize {
        self.queues.flights.len()
    }
    /// Settle a lost callback without asserting that the provider rolled back.
    pub fn expire(&mut self, id: &PlatformRequestId) -> bool {
        if !self.queues.flights.contains_key(id) {
            return false;
        }
        self.queues
            .finish(id.clone(), Err(PlatformError::UnknownOutcome));
        true
    }
    /// Move completions only into empty ECS capacity. Overlay state is always projected.
    pub fn stage_ingress(&mut self, into: &mut PlatformIngress) {
        for (provider, adapter) in &self.adapters {
            let generation = adapter.account_generation();
            self.queues
                .synchronize(provider, generation, adapter.as_ref());
            // Queue ownership tracks observations. Only validation can grant dispatch.
            if self.snapshot.0.get(provider).is_some_and(|snapshot| {
                snapshot.account_generation != generation
                    || !adapter.account_clock().is_current(generation)
            }) {
                self.snapshot.0.remove(provider);
            }
        }
        self.queues.ingress.validate();
        into.validate();
        into.overlays.clone_from(&self.queues.ingress.overlays);
        let count = self
            .queues
            .capacity
            .saturating_sub(into.depth())
            .min(self.ingress().depth());
        into.events
            .extend(self.queues.ingress.events.drain(..count));
    }
    pub fn dispatch_commands(&mut self, commands: &mut PlatformCommands, limit: usize) -> usize {
        let mut blocked_cloud_slots: BTreeSet<_> = self
            .queues
            .flights
            .iter()
            .filter_map(|(id, kind)| {
                kind.slot()
                    .map(|slot| (id.provider_id.clone(), slot.to_owned()))
            })
            .collect();
        let mut cloud_count = blocked_cloud_slots.len();
        let mut dispatched = 0;
        let mut cursor = 0;
        while dispatched < limit && cursor < commands.depth() {
            if self.queues.full() {
                self.queues.stats.backpressure += 1;
                break;
            }
            let (id, command) = &commands.pending[cursor];
            let snapshot = self.snapshot.0.get(&id.provider_id);
            let slot = match command {
                PlatformCommand::Cloud(request) if snapshot.is_some() => {
                    let key = (id.provider_id.clone(), request.slot().to_owned());
                    // A skipped operation keeps its position and blocks later
                    // reads and writes, even when the global cap caused the skip.
                    if cloud_count >= 4 || blocked_cloud_slots.contains(&key) {
                        blocked_cloud_slots.insert(key);
                        self.queues.stats.backpressure += 1;
                        cursor += 1;
                        continue;
                    }
                    Some(key)
                }
                _ => None,
            };
            let (id, command) = commands
                .pending
                .remove(cursor)
                .expect("cursor within queue");
            let kind = match &command {
                PlatformCommand::Cloud(CloudRequest::Put { slot, .. }) => {
                    FlightKind::CloudPut(slot.clone())
                }
                PlatformCommand::Cloud(CloudRequest::Get { slot }) => {
                    FlightKind::CloudGet(slot.clone())
                }
                _ => FlightKind::Other,
            };
            self.queues.flights.insert(id.clone(), kind);
            dispatched += 1;
            let result = match (snapshot, self.adapters.get_mut(&id.provider_id)) {
                (Some(c), Some(a))
                    if a.account_generation() != id.account_generation
                        || c.account_generation != id.account_generation =>
                {
                    Err(PlatformError::StaleAccount)
                }
                (Some(_), Some(a)) => command.dispatch(id.clone(), a.as_mut()),
                _ => Err(PlatformError::InvalidAdapter),
            };
            if let Err(error) = result {
                self.queues.finish(id, Err(error));
            } else if let Some(key) = slot {
                blocked_cloud_slots.insert(key);
                cloud_count += 1;
            }
        }
        dispatched
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn pump_callbacks(&mut self, budget: PlatformPollBudget) -> Result<(), PlatformError> {
        let start = std::time::Instant::now();
        self.pump_with_clock(budget, || start.elapsed())
    }
    /// Browser hosts supply their monotonic clock without linking browser APIs here.
    pub fn pump_with_clock(
        &mut self,
        mut budget: PlatformPollBudget,
        mut now: impl FnMut() -> Duration,
    ) -> Result<(), PlatformError> {
        let start = now();
        let mut result = Ok(());
        let mut record_error = |error| {
            if result.is_ok() || error == PlatformError::InvalidAdapter {
                result = Err(error);
            }
        };
        let count = self.adapters.len();
        let mut providers: Vec<_> = self.adapters.iter_mut().collect();
        providers.rotate_left(self.cursor);
        for (p, a) in providers {
            let generation = a.account_generation();
            self.queues.synchronize(p, generation, a.as_ref());
            let mut sink = PlatformEventSink {
                provider: p,
                generation,
                remaining: budget.max_events,
                queues: &mut self.queues,
            };
            if let Err(error) = a.poll(budget, &mut sink) {
                record_error(error);
            }
            budget.max_events = sink.remaining();
            match adapter::validate(a.as_mut()) {
                Ok(c) => {
                    self.queues.synchronize(p, c.account_generation, a.as_ref());
                    self.snapshot.0.insert(p.clone(), c);
                }
                Err(e) => {
                    self.queues.switch(p);
                    self.snapshot.0.remove(p);
                    record_error(e);
                }
            }
        }
        if count > 0 {
            self.cursor = (self.cursor + 1) % count;
        }
        let stats = &mut self.queues.stats;
        stats.polls += 1;
        stats.last_poll = now().saturating_sub(start);
        if stats.last_poll > budget.soft_limit {
            stats.over_budget += 1
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockFault, MockPlatformAdapter};

    #[test]
    fn full_overlay_table_does_not_block_reserved_cloud_completion() {
        let mut host = PlatformHost::new(1);
        let sdk = MockPlatformAdapter::new("store");
        host.register(Box::new(sdk.clone())).unwrap();
        let mut sink = PlatformEventSink {
            provider: "other",
            generation: 0,
            remaining: OverlayStateTable::CAPACITY,
            queues: &mut host.queues,
        };
        for i in 0..OverlayStateTable::CAPACITY {
            sink.overlay(0, i.to_string(), true).unwrap();
        }
        sdk.inject(MockFault::OverlayOpened);
        let mut commands = PlatformCommands::default();
        let id = commands
            .try_push(
                "store",
                0,
                PlatformCommand::Cloud(CloudRequest::Get { slot: "s".into() }),
            )
            .unwrap();
        host.dispatch_commands(&mut commands, 1);
        assert_eq!(
            host.pump_with_clock(Default::default(), || Duration::ZERO),
            Err(PlatformError::QueueFull)
        );
        assert_eq!(host.in_flight(), 0);
        assert!(
            matches!(host.queues.ingress.drain().next(), Some(PlatformEvent::Completed(actual, Ok(PlatformResponse::Cloud { .. }))) if actual == id)
        );
        host.queues.ingress.overlays.reset("other");
        host.pump_with_clock(Default::default(), || Duration::ZERO)
            .unwrap();
        assert!(host.ingress().overlays.active());
    }
}
