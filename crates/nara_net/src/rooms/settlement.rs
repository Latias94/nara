use crate::{
    NetError,
    participant::{AuthorityDomain, SettledHostEffect, SettlementHook},
    timeline::settled_to_nara_tick,
};
use nara_ecs::World;
use reelback_core::{CompletedTick, ConfirmedEffectQueue, EffectId};

struct Batch {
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
    generation: u64,
}
impl SettlementCoordinator {
    pub fn new(domain: AuthorityDomain, delivered: u64) -> Self {
        Self {
            domain,
            delivered,
            hooks: vec![],
            pending: None,
            generation: 0,
        }
    }
    pub fn register(&mut self, hook: Box<dyn SettlementHook>) -> Result<(), NetError> {
        if self.pending.is_some() || self.hooks.iter().any(|h| h.id() == hook.id()) {
            return Err(NetError::InvalidConfig("duplicate or late settlement hook"));
        }
        self.hooks.push(hook);
        self.hooks.sort_by_key(|h| h.id());
        Ok(())
    }
    pub(super) fn install_watermark(&mut self, through: u64) {
        self.delivered = through;
        self.generation = u64::MAX;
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
        if generation != self.generation {
            for h in &self.hooks {
                h.reconcile_after_restore(world, generation)?
            }
            self.generation = generation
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
        publish: impl FnOnce(&[SettledHostEffect]) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        self.drive(
            world,
            owner,
            tick,
            generation,
            || queue.drain_confirmed(tick),
            publish,
        )
    }
    pub(super) fn drive(
        &mut self,
        world: &mut World,
        owner: Option<AuthorityDomain>,
        tick: CompletedTick,
        generation: u64,
        drain: impl FnOnce() -> Vec<(EffectId, SettledHostEffect)>,
        publish: impl FnOnce(&[SettledHostEffect]) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        if owner != Some(self.domain) {
            return Err(NetError::InvalidConfig(
                "settlement authority frozen or changed",
            ));
        }
        self.reconcile_after_restore(world, generation)?;
        let through = settled_to_nara_tick(tick)?;
        if through <= self.delivered {
            return Ok(());
        }
        if self.pending.is_none() {
            let mut items = vec![];
            for (id, mut e) in drain() {
                e.settled_nara_tick = settled_to_nara_tick(CompletedTick(id.frame.get()))?;
                if e.settled_nara_tick > self.delivered {
                    items.push(e)
                }
            }
            self.pending = Some(Batch {
                through,
                next_hook: 0,
                items,
            })
        }
        let b = self
            .pending
            .as_mut()
            .ok_or(NetError::InvalidConfig("missing batch"))?;
        if b.through > through {
            return Err(NetError::InvalidConfig("settlement rewind"));
        }
        while let Some(h) = self.hooks.get(b.next_hook) {
            b.items
                .extend(h.settle(world, b.through, generation, self.domain)?);
            b.next_hook += 1
        }
        let key = |e: &SettledHostEffect| (e.settled_nara_tick, e.source, e.ordinal);
        b.items.sort_by_key(key);
        if b.items.windows(2).any(|w| key(&w[0]) == key(&w[1]))
            || b.items
                .iter()
                .any(|e| e.settled_nara_tick <= self.delivered || e.settled_nara_tick > b.through)
        {
            return Err(NetError::InvalidConfig("duplicate or out-of-range effect"));
        }
        publish(&b.items)?;
        self.delivered = b.through;
        self.pending = None;
        Ok(())
    }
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
    use reelback_core::AbortDisposition;
    NetError::RollbackAborted {
        disposition: match a.disposition {
            AbortDisposition::CleanPreMutation => "clean_pre_mutation",
            AbortDisposition::RescuedToPrePlan => "rescued_to_pre_plan",
            AbortDisposition::WorldMutated { .. } => "world_mutated",
        },
        reason: format!("{a:?}"),
    }
}
