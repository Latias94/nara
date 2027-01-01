use crate::{
    NetError,
    participant::{AuthorityDomain, SettledHostEffect, SettlementHook, is_reserved_effect_source},
    timeline::settled_to_nara_tick,
};
use nara_app::SettlementBoundary;
use nara_ecs::World;
use reelback_core::{CompletedTick, ConfirmedEffectQueue, EffectId};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SettlementProgress {
    pub delivered_through: u64,
    pub has_pending: bool,
}
struct Batch {
    invalid: bool,
    through: u64,
    next_hook: usize,
    items: Vec<SettledHostEffect>,
}
/// One coordinator per match and delivery domain, outside rollback state.
pub struct SettlementCoordinator {
    domain: AuthorityDomain,
    hooks: Vec<Box<dyn SettlementHook>>,
    delivered: u64,
    pending: Option<Batch>,
    generation: Option<u64>,
}
impl SettlementCoordinator {
    pub fn new(domain: AuthorityDomain, delivered: u64) -> Self {
        Self {
            domain,
            delivered,
            hooks: vec![],
            pending: None,
            generation: Some(0),
        }
    }
    pub fn register(&mut self, hook: Box<dyn SettlementHook>) -> Result<(), NetError> {
        if hook.id().is_empty()
            || hook.source().is_empty()
            || is_reserved_effect_source(hook.source())
            || self.pending.is_some()
            || self
                .hooks
                .iter()
                .any(|h| h.id() == hook.id() || h.source() == hook.source())
        {
            return Err(NetError::InvalidConfig("duplicate or late settlement hook"));
        }
        self.hooks.push(hook);
        self.hooks.sort_by_key(|h| h.id());
        Ok(())
    }
    pub(crate) fn register_all(
        &mut self,
        hooks: &mut std::collections::BTreeMap<&'static str, Box<dyn SettlementHook>>,
    ) -> Result<(), NetError> {
        if hooks.is_empty() {
            return Ok(());
        }
        if self.pending.is_some() {
            return Err(NetError::InvalidConfig("pending settlement"));
        }
        let mut seen_ids = std::collections::HashSet::new();
        let mut seen_sources = std::collections::HashSet::new();
        for hook in hooks.values() {
            let id = hook.id();
            let source = hook.source();
            if id.is_empty()
                || source.is_empty()
                || is_reserved_effect_source(source)
                || !seen_ids.insert(id)
                || !seen_sources.insert(source)
                || self
                    .hooks
                    .iter()
                    .any(|h| h.id() == id || h.source() == source)
            {
                return Err(NetError::InvalidConfig("duplicate or late settlement hook"));
            }
        }
        while let Some((_, hook)) = hooks.pop_first() {
            self.hooks.push(hook);
        }
        self.hooks.sort_by_key(|h| h.id());
        Ok(())
    }
    /// Explicitly take custody of a failed match's staged effects before replacing its
    /// session. The caller must archive or discard them under the old match identity.
    #[must_use]
    pub fn abandon_pending(&mut self) -> Option<(u64, Vec<SettledHostEffect>)> {
        self.pending.take().map(|b| (b.through, b.items))
    }
    pub(super) fn reset_session(&mut self) -> Result<(), NetError> {
        if self.has_pending() {
            return Err(NetError::InvalidConfig(
                "dispose pending settlement before session reset",
            ));
        }
        self.install_watermark(0);
        Ok(())
    }
    pub(super) fn progress(&self) -> SettlementProgress {
        SettlementProgress {
            delivered_through: self.delivered,
            has_pending: self.has_pending(),
        }
    }
    pub(super) fn install_watermark(&mut self, through: u64) {
        self.delivered = through;
        self.invalidate_restore_generation();
    }
    pub(super) fn invalidate_restore_generation(&mut self) {
        self.generation = None;
    }
    pub fn delivered_through(&self) -> u64 {
        self.delivered
    }
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn reconcile_after_restore(
        &mut self,
        world: &mut World,
        generation: u64,
    ) -> Result<(), NetError> {
        if Some(generation) != self.generation {
            for h in &self.hooks {
                h.reconcile_after_restore(world, generation)?
            }
            self.generation = Some(generation);
        }
        Ok(())
    }
    /// Pass None while frozen. The publisher accepts the complete slice atomically.
    pub fn settle(
        &mut self,
        world: &mut World,
        owner: Option<AuthorityDomain>,
        tick: CompletedTick,
        generation: u64,
        queue: &mut ConfirmedEffectQueue<SettledHostEffect>,
        publish: impl FnMut(&[SettledHostEffect]) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        self.drive(
            world,
            owner,
            SettlementBoundary {
                completed_fixed_tick: settled_to_nara_tick(tick)?,
                restore_generation: generation,
            },
            || queue.drain_confirmed(tick),
            publish,
        )
        .map(|_| ())
    }
    pub(super) fn drive<I: IntoIterator<Item = (EffectId, SettledHostEffect)>>(
        &mut self,
        world: &mut World,
        owner: Option<AuthorityDomain>,
        boundary: SettlementBoundary,
        drain: impl FnOnce() -> I,
        mut publish: impl FnMut(&[SettledHostEffect]) -> Result<(), NetError>,
    ) -> Result<SettlementProgress, NetError> {
        let through = boundary.completed_fixed_tick;
        let generation = boundary.restore_generation;
        if owner != Some(self.domain) {
            return Err(NetError::InvalidConfig(
                "settlement authority frozen or changed",
            ));
        }
        self.reconcile_after_restore(world, generation)?;
        if let Some(batch) = &self.pending {
            if batch.through > through {
                return Err(NetError::InvalidConfig("settlement rewind"));
            }
            self.publish_pending(world, generation, &mut publish)?;
        }
        if through > self.delivered {
            let mut items = vec![];
            for (id, mut e) in drain() {
                e.settled_nara_tick = settled_to_nara_tick(CompletedTick(id.frame.get()))?;
                if e.settled_nara_tick > self.delivered {
                    items.push(e)
                }
            }
            let invalid = !validate_producer(&mut items, self.delivered, through)
                || items
                    .iter()
                    .any(|e| self.hooks.iter().any(|h| h.source() == e.source));
            self.pending = Some(Batch {
                through,
                next_hook: 0,
                items,
                invalid,
            });
            self.publish_pending(world, generation, &mut publish)?;
        }
        Ok(self.progress())
    }
    fn publish_pending(
        &mut self,
        world: &mut World,
        generation: u64,
        publish: &mut impl FnMut(&[SettledHostEffect]) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        let b = self
            .pending
            .as_mut()
            .ok_or(NetError::InvalidConfig("missing batch"))?;
        // Validate the journal before calling any hook. A successful hook is never
        // called twice, even when it violates its contract. Retain malformed batches
        // for explicit disposition instead of publishing a partial result.
        while !b.invalid
            && let Some(h) = self.hooks.get(b.next_hook)
        {
            let mut effects = h.settle(world, b.through, generation, self.domain)?;
            b.invalid = effects.iter().any(|e| e.source != h.source())
                || !validate_producer(&mut effects, self.delivered, b.through);
            b.items.extend(effects);
            b.next_hook += 1;
        }
        if b.invalid {
            return Err(NetError::InvalidConfig(
                "invalid settlement source, ordinal or tick",
            ));
        }
        b.items.sort_by_key(effect_key);
        publish(&b.items)?;
        self.delivered = b.through;
        self.pending = None;
        Ok(())
    }
}
fn effect_key(e: &SettledHostEffect) -> (u64, &'static str, u32) {
    (e.settled_nara_tick, e.source, e.ordinal)
}
fn validate_producer(items: &mut [SettledHostEffect], delivered: u64, through: u64) -> bool {
    items.sort_by_key(effect_key);
    items.iter().all(|e| {
        !e.source.is_empty() && e.settled_nara_tick > delivered && e.settled_nara_tick <= through
    }) && items
        .windows(2)
        .all(|w| effect_key(&w[0]) != effect_key(&w[1]))
}
#[test]
fn failed_publication_retries_the_same_batch() {
    let d = AuthorityDomain::ArenaCommitted;
    let mut c = SettlementCoordinator::new(d, 0);
    let mut q = ConfirmedEffectQueue::default();
    let mut w = World::new();
    q.emit_live(
        EffectId {
            frame: reelback_core::BeforeFrame(0),
            source: reelback_core::EntityKey::try_from_raw(1, 0).unwrap(),
            ordinal: 0,
        },
        SettledHostEffect {
            source: "game",
            ordinal: 0,
            settled_nara_tick: 0,
            payload: vec![1],
        },
    );
    assert!(
        c.settle(&mut w, Some(d), CompletedTick(0), 0, &mut q, |_| Err(
            NetError::InvalidConfig("busy")
        ))
        .is_err()
    );
    assert_eq!(c.delivered_through(), 0);
    c.settle(&mut w, Some(d), CompletedTick(0), 1, &mut q, |b| {
        assert_eq!(b[0].settled_nara_tick, 1);
        Ok(())
    })
    .unwrap();
    assert_eq!(c.delivered_through(), 1);
}
#[test]
fn partial_hook_success_is_retained_across_retry_and_reconciled() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Hook(&'static str, Arc<AtomicUsize>, Arc<AtomicUsize>);
    impl SettlementHook for Hook {
        fn id(&self) -> &'static str {
            self.0
        }
        fn settle(
            &self,
            _: &mut World,
            t: u64,
            _: u64,
            _: AuthorityDomain,
        ) -> Result<Vec<SettledHostEffect>, NetError> {
            if self.1.fetch_add(1, Ordering::Relaxed) == 0 && self.0 == "z" {
                return Err(NetError::InvalidConfig("retry"));
            }
            Ok(vec![SettledHostEffect {
                source: self.0,
                settled_nara_tick: t,
                ordinal: 0,
                payload: vec![],
            }])
        }
        fn reconcile_after_restore(&self, _: &mut World, _: u64) -> Result<(), NetError> {
            self.2.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    let a = Arc::new(AtomicUsize::new(0));
    let restores = Arc::new(AtomicUsize::new(0));
    let d = AuthorityDomain::RelayOwner { epoch: 2 };
    let mut c = SettlementCoordinator::new(d, 0);
    c.register(Box::new(Hook("z", Default::default(), restores.clone())))
        .unwrap();
    c.register(Box::new(Hook("a", a.clone(), restores.clone())))
        .unwrap();
    let mut w = World::new();
    let mut q = ConfirmedEffectQueue::new();
    assert!(
        c.settle(&mut w, None, CompletedTick(1), 0, &mut q, |_| Ok(()))
            .is_err()
    );
    assert!(
        c.settle(&mut w, Some(d), CompletedTick(1), 0, &mut q, |_| Ok(()))
            .is_err()
    );
    c.settle(&mut w, Some(d), CompletedTick(1), 1, &mut q, |batch| {
        assert_eq!([batch[0].source, batch[1].source], ["a", "z"]);
        Ok(())
    })
    .unwrap();
    c.settle(&mut w, Some(d), CompletedTick(1), 2, &mut q, |_| panic!())
        .unwrap();
    assert_eq!(a.load(Ordering::Relaxed), 1);
    assert_eq!(restores.load(Ordering::Relaxed), 4);
}
pub(super) fn aborted(a: reelback_core::RollbackAbort<NetError>) -> NetError {
    NetError::Rollback(Box::new(a))
}

#[test]
fn retry_then_advance_preserves_partial_delivery() {
    let d = AuthorityDomain::ArenaCommitted;
    let mut c = SettlementCoordinator::new(d, 0);
    let mut world = World::new();
    let boundary = |completed_fixed_tick| SettlementBoundary {
        completed_fixed_tick,
        restore_generation: 1,
    };

    let journal = |frame| {
        vec![(
            EffectId {
                frame: reelback_core::BeforeFrame(frame),
                source: reelback_core::EntityKey::try_from_raw(1, 0).unwrap(),
                ordinal: 0,
            },
            SettledHostEffect {
                source: "game",
                ordinal: 0,
                settled_nara_tick: 0,
                payload: vec![frame as u8],
            },
        )]
    };
    assert!(
        c.drive(
            &mut world,
            Some(d),
            boundary(5),
            || journal(4),
            |_| Err(NetError::InvalidConfig("busy"))
        )
        .is_err()
    );
    assert!(c.reset_session().is_err());
    let mut calls = 0;
    let mut drains = 0;
    assert!(
        c.drive(
            &mut world,
            Some(d),
            boundary(8),
            || {
                drains += 1;
                journal(7)
            },
            |items| {
                calls += 1;
                assert_eq!(items[0].payload, [if calls == 1 { 4 } else { 7 }]);
                if calls == 2 {
                    Err(NetError::InvalidConfig("busy"))
                } else {
                    Ok(())
                }
            }
        )
        .is_err()
    );
    assert_eq!((calls, drains), (2, 1));
    assert_eq!(
        c.progress(),
        SettlementProgress {
            delivered_through: 5,
            has_pending: true
        }
    );
    assert_eq!(
        c.drive(
            &mut world,
            Some(d),
            boundary(8),
            || -> Vec<_> { panic!() },
            |batch| {
                assert_eq!(batch[0].payload, [7]);
                Ok(())
            }
        )
        .unwrap(),
        SettlementProgress {
            delivered_through: 8,
            has_pending: false
        }
    );
}

#[test]
fn hooks_own_disjoint_sources_even_across_retries() {
    struct Bad(&'static str);
    impl SettlementHook for Bad {
        fn id(&self) -> &'static str {
            self.0
        }
        fn settle(
            &self,
            _: &mut World,
            tick: u64,
            _: u64,
            _: AuthorityDomain,
        ) -> Result<Vec<SettledHostEffect>, NetError> {
            Ok(vec![SettledHostEffect {
                source: "other",
                ordinal: 0,
                settled_nara_tick: tick,
                payload: vec![],
            }])
        }
    }
    let d = AuthorityDomain::ArenaCommitted;
    let mut c = SettlementCoordinator::new(d, 0);
    c.register(Box::new(Bad("arena.ai"))).unwrap();
    assert!(c.register(Box::new(Bad("other.ai"))).is_err());
    let mut q = ConfirmedEffectQueue::new();
    let mut world = World::new();
    for _ in 0..2 {
        assert!(
            c.settle(
                &mut world,
                Some(d),
                CompletedTick(0),
                0,
                &mut q,
                |_| panic!()
            )
            .is_err()
        );
    }
    let (through, items) = c.abandon_pending().unwrap();
    assert_eq!((through, items.len()), (1, 1));
    c.reset_session().unwrap();
}
