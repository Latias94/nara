use crate::*;
use std::{collections::BTreeMap, marker::PhantomData, rc::Rc, time::Duration};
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
    CloudGet,
    CloudPut(String),
}
#[derive(Default)]
pub(crate) struct Queues {
    capacity: usize,
    // Each accepted request owns a future completion slot. Cloud writes additionally own a slot lock.
    flights: BTreeMap<PlatformRequestId, FlightKind>,
    pub(crate) accounts: BTreeMap<String, std::sync::Arc<crate::lobby::Account>>,
    pub(crate) ingress: PlatformIngress,
    pub(crate) stats: PlatformStats,
}
impl Queues {
    pub(crate) fn full(&self) -> bool {
        self.flights.len() + self.ingress.depth() >= self.capacity
    }
    pub(crate) fn finish(
        &mut self,
        id: PlatformRequestId,
        result: Result<PlatformResponse, PlatformError>,
    ) {
        if self.flights.remove(&id).is_some() {
            self.ingress
                .events
                .push_back(PlatformEvent::Completed(id, result))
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
        for event in &mut self.ingress.events {
            if let PlatformEvent::Completed(id, result) = event
                && id.provider_id == provider
            {
                *result = Err(PlatformError::StaleAccount);
            }
        }
        self.ingress.events.retain(|event| {
            !matches!(event, PlatformEvent::JoinRequested(request) if request.provider == provider)
        });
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
        if p.is_empty() || p.len() > 256 {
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
            if self.snapshot.get(provider).account_generation != generation {
                // No capabilities from the previous account survive projection.
                self.snapshot.0.insert(
                    provider.clone(),
                    ProviderCapabilities {
                        account_generation: generation,
                        ..Default::default()
                    },
                );
            }
        }
        self.queues.ingress.prune_invites();
        into.prune_invites();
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
        let mut dispatched = 0;
        for _ in 0..commands.depth().min(limit) {
            if self.queues.full() {
                self.queues.stats.backpressure += 1;
                break;
            }
            let (id, command) = commands.pending.pop_front().expect("bounded by depth");
            let kind = match &command {
                PlatformCommand::Cloud(CloudRequest::Put { slot, .. }) => {
                    FlightKind::CloudPut(slot.clone())
                }
                PlatformCommand::Cloud(CloudRequest::Get { .. }) => FlightKind::CloudGet,
                _ => FlightKind::Other,
            };
            if kind != FlightKind::Other
                && (self
                    .queues
                    .flights
                    .values()
                    .filter(|k| **k != FlightKind::Other)
                    .count()
                    >= 4
                    || matches!(kind, FlightKind::CloudPut(_))
                        && self.queues.flights.iter().any(|(other, flight)| {
                            other.provider_id == id.provider_id && flight == &kind
                        }))
            {
                commands.pending.push_back((id, command));
                continue;
            }
            self.queues.flights.insert(id.clone(), kind);
            dispatched += 1;
            let result = match self.adapters.get_mut(&id.provider_id) {
                None => Err(PlatformError::Capability(CapabilityStatus::Unavailable)),
                Some(a)
                    if a.account_generation() != id.account_generation
                        || self.snapshot.get(&id.provider_id).account_generation
                            != id.account_generation =>
                {
                    Err(PlatformError::StaleAccount)
                }
                Some(a) => command.dispatch(id.clone(), a.as_mut()),
            };
            if let Err(error) = result {
                self.queues.finish(id, Err(error))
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
                result = Err(error)
            }
            budget.max_events = sink.remaining();
            match adapter::validate(a.as_mut()) {
                Ok(c) => {
                    self.queues.synchronize(p, c.account_generation, a.as_ref());
                    self.snapshot.0.insert(p.clone(), c);
                }
                Err(e) => {
                    self.queues
                        .synchronize(p, a.account_generation(), a.as_ref());
                    self.snapshot.0.remove(p);
                    result = Err(e)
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
