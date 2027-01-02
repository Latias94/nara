//! Submission owner drives publication independently from physical completion.
use super::{
    GpuEpoch, HistoryTransaction, HistoryTransactionId as Id, HistoryTransactionState as State,
    HistoryVersionPoolConfig, SubmissionTicket, TemporalViewId, WgpuRenderError,
};
use std::collections::HashMap;

/// Callbacks are infallible. Validate every participating producer before committing.
pub trait HistoryHook {
    fn submitted(&mut self, _id: Id, _ticket: SubmissionTicket) {}
    fn retire_views(&mut self, _matches: &dyn Fn(TemporalViewId) -> bool) {}
    fn commit(&mut self, id: Id);
    fn abort(&mut self, id: Id);
    fn retire(&mut self, id: Id);
}

/// A producer retains aborted resources until retirement and keeps the committed value
/// independently of the submission lifetime. Use one instance per history key.
pub struct HistoryCandidates<T> {
    committed: Option<std::sync::Arc<T>>,
    versions: HashMap<Id, std::sync::Arc<T>>,
}
impl<T> Default for HistoryCandidates<T> {
    fn default() -> Self {
        Self {
            committed: None,
            versions: HashMap::new(),
        }
    }
}
impl<T> HistoryCandidates<T> {
    pub fn committed(&self) -> Option<&T> {
        self.committed.as_deref()
    }
    pub fn candidate(&self, id: Id) -> Option<&T> {
        self.versions.get(&id).map(AsRef::as_ref)
    }
    /// Stage the transaction handle delivered in the active view plan.
    pub fn stage(&mut self, id: Id, value: T) -> Result<(), WgpuRenderError> {
        let std::collections::hash_map::Entry::Vacant(slot) = self.versions.entry(id) else {
            return Err(WgpuRenderError::InvalidTarget("history already staged"));
        };
        slot.insert(std::sync::Arc::new(value));
        Ok(())
    }
}
impl<T> HistoryHook for HistoryCandidates<T> {
    fn commit(&mut self, id: Id) {
        if let Some(value) = self.versions.get(&id) {
            self.committed = Some(value.clone());
        }
    }
    fn abort(&mut self, _: Id) {}
    fn retire(&mut self, id: Id) {
        self.versions.remove(&id);
    }
}

pub struct HistoryTransactions {
    epoch: GpuEpoch,
    live: Vec<HistoryTransaction>,
}
impl HistoryTransactions {
    pub fn new(epoch: GpuEpoch) -> Self {
        Self {
            epoch,
            live: Vec::new(),
        }
    }
    pub fn get(&self, id: Id) -> Option<&HistoryTransaction> {
        self.live.iter().find(|t| t.id == id)
    }
    pub fn handle(&self, id: Id) -> Option<super::HistoryTransactionHandle> {
        let t = self.get(id)?;
        matches!(t.state, State::Reserved | State::Recorded).then_some(
            super::HistoryTransactionHandle {
                id,
                view: t.view,
                speculative_parent: t.speculative_parent,
                versions: t.versions,
            },
        )
    }
    pub(super) fn saturated(&self, view: TemporalViewId, config: HistoryVersionPoolConfig) -> bool {
        let chain = self.live.iter().filter(|t| t.view == view);
        chain.clone().count() >= usize::from(config.version_count())
            || chain
                .filter(|t| !matches!(t.state, State::Committed(_)))
                .count()
                >= usize::from(config.max_in_flight)
    }
    pub fn reserve(
        &mut self,
        view: TemporalViewId,
        config: HistoryVersionPoolConfig,
        publish_dependencies: Vec<Id>,
    ) -> Result<Id, WgpuRenderError> {
        if view.epoch != self.epoch
            || publish_dependencies.iter().any(|&id| {
                self.get(id)
                    .is_none_or(|t| t.view == view || matches!(t.state, State::Aborted(_)))
            })
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid history publication dependency",
            ));
        }
        if self.saturated(view, config) {
            return Err(WgpuRenderError::TargetsBusy);
        }
        let chain = self.live.iter().filter(|t| t.view == view);
        let speculative_parent = chain
            .rev()
            .find(|t| {
                matches!(
                    t.state,
                    State::Reserved | State::Recorded | State::Pending(_)
                )
            })
            .map(|t| t.id);
        // Hooks also receive transactions from explicit plans in this epoch.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let serial = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| WgpuRenderError::Capacity("history transactions"))?;
        let id = Id {
            epoch: self.epoch,
            serial,
        };
        self.live.push(HistoryTransaction {
            id,
            view,
            speculative_parent,
            versions: config.version_count(),
            publish_dependencies,
            state: State::Reserved,
        });
        Ok(id)
    }
    pub fn record(&mut self, id: Id) -> bool {
        let Some(t) = self
            .live
            .iter_mut()
            .find(|t| t.id == id && t.state == State::Reserved)
        else {
            return false;
        };
        t.state = State::Recorded;
        true
    }
    pub fn submit(&mut self, id: Id, ticket: SubmissionTicket) -> bool {
        let Some(t) = self
            .live
            .iter_mut()
            .find(|t| t.id == id && t.state == State::Recorded && ticket.epoch == id.epoch)
        else {
            return false;
        };
        t.state = State::Pending(ticket);
        true
    }
    /// Invoke after successful GPU completion, publication and any presentation receipt.
    /// A false result leaves a blocked child pending until its dependencies commit.
    pub fn commit(&mut self, id: Id, hooks: &mut dyn HistoryHook) -> bool {
        let Some(i) = self.live.iter().position(|t| t.id == id) else {
            return false;
        };
        let t = &self.live[i];
        let State::Pending(ticket) = t.state else {
            return false;
        };
        if t.speculative_parent
            .iter()
            .chain(&t.publish_dependencies)
            .any(|&dep| {
                self.get(dep)
                    .is_some_and(|t| !matches!(t.state, State::Committed(_)))
            })
        {
            return false;
        }
        self.live[i].state = State::Committed(ticket);
        hooks.commit(id);
        true
    }
    pub fn abort(&mut self, id: Id, hooks: &mut dyn HistoryHook) -> bool {
        if self
            .get(id)
            .is_none_or(|t| matches!(t.state, State::Committed(_) | State::Aborted(_)))
        {
            return false;
        }
        // Dependencies always refer to earlier reservations. One ordered pass closes the DAG.
        let mut failed = std::collections::HashSet::from([id]);
        for t in &mut self.live {
            if t.id != id
                && !t
                    .speculative_parent
                    .iter()
                    .chain(&t.publish_dependencies)
                    .any(|dep| failed.contains(dep))
            {
                continue;
            }
            let ticket = match t.state {
                State::Committed(_) | State::Aborted(_) => continue,
                State::Pending(ticket) => Some(ticket),
                _ => None,
            };
            failed.insert(t.id);
            t.state = State::Aborted(ticket);
            hooks.abort(t.id);
        }
        true
    }
    pub fn retire(&mut self, id: Id, hooks: &mut dyn HistoryHook) -> bool {
        let Some(i) = self
            .live
            .iter()
            .position(|t| t.id == id && matches!(t.state, State::Committed(_) | State::Aborted(_)))
        else {
            return false;
        };
        self.live.remove(i);
        hooks.retire(id);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RenderFrameSourceGeneration, RenderImage2d, RenderTarget, RenderViewId};
    #[test]
    fn e18_e20_late_failure_closes_only_the_dependent_subgraph() {
        let epoch = GpuEpoch::next().unwrap();
        let mut tx = HistoryTransactions::new(epoch);
        let view = TemporalViewId {
            epoch,
            source: RenderFrameSourceGeneration::try_acquire().unwrap(),
            view_id: RenderViewId::try_acquire().unwrap(),
            target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
            registration_generation: 1,
        };
        let cfg = HistoryVersionPoolConfig { max_in_flight: 2 };
        let a = tx.reserve(view, cfg, vec![]).unwrap();
        let independent = HistoryTransactions::new(epoch)
            .reserve(view, cfg, vec![])
            .unwrap();
        assert_ne!(a, independent);
        assert!(tx.get(independent).is_none());
        let b = tx.reserve(view, cfg, vec![]).unwrap();
        assert!(tx.reserve(view, cfg, vec![]).is_err());
        let main = tx
            .reserve(
                TemporalViewId {
                    target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
                    ..view
                },
                cfg,
                vec![a],
            )
            .unwrap();
        assert_eq!(tx.get(main).unwrap().speculative_parent, None);
        assert_eq!(tx.handle(b).unwrap().speculative_parent(), Some(a));
        let c = tx
            .reserve(
                TemporalViewId {
                    view_id: RenderViewId::try_acquire().unwrap(),
                    ..view
                },
                cfg,
                vec![],
            )
            .unwrap();
        let mut producer = HistoryCandidates::default();
        for id in [a, b, main, c] {
            producer.stage(id, id.serial).unwrap();
            assert!(tx.record(id));
            assert!(tx.submit(
                id,
                SubmissionTicket {
                    epoch,
                    serial: id.serial
                }
            ));
        }
        assert!(!tx.commit(b, &mut producer));
        assert!(tx.abort(a, &mut producer));
        for id in [a, b, main] {
            assert!(matches!(tx.get(id).unwrap().state, State::Aborted(Some(_))));
            assert!(producer.candidate(id).is_some());
            assert!(tx.retire(id, &mut producer));
            assert!(producer.candidate(id).is_none());
        }
        assert!(tx.commit(c, &mut producer));
        assert!(tx.retire(c, &mut producer));
        assert_eq!(producer.committed(), Some(&c.serial));
        let epoch = GpuEpoch::next().unwrap();
        let mut next = HistoryTransactions::new(epoch);
        let current = next
            .reserve(TemporalViewId { epoch, ..view }, cfg, vec![])
            .unwrap();
        assert_ne!(a.serial, current.serial);
        assert!(!next.abort(a, &mut producer));
        assert!(next.record(current));
        assert!(!next.submit(
            current,
            SubmissionTicket {
                epoch: a.epoch,
                serial: current.serial
            }
        ));
        assert!(!next.commit(a, &mut producer));
        assert!(!next.retire(a, &mut producer));
        assert_eq!(next.get(current).unwrap().state, State::Recorded);
    }
}

#[test]
fn e18_reserve_encode_submit_and_cancel_failures_do_not_publish_or_free_pending_slots() {
    use crate::{RenderFrameSourceGeneration, RenderTarget, RenderViewId};
    let epoch = GpuEpoch::next().unwrap();
    let view = TemporalViewId {
        epoch,
        source: RenderFrameSourceGeneration::try_acquire().unwrap(),
        target: RenderTarget::PrimaryWindow,
        registration_generation: 1,
        view_id: RenderViewId::try_acquire().unwrap(),
    };
    let mut tx = HistoryTransactions::new(epoch);
    let cfg = HistoryVersionPoolConfig { max_in_flight: 1 };
    let mut values = HistoryCandidates::default();
    let first = tx.reserve(view, cfg, vec![]).unwrap();
    values.stage(first, 1).unwrap();
    assert!(
        tx.record(first)
            && tx.submit(first, SubmissionTicket { epoch, serial: 1 })
            && tx.commit(first, &mut values)
            && tx.retire(first, &mut values)
    );
    for phase in 0..4 {
        let id = tx.reserve(view, cfg, vec![]).unwrap();
        values.stage(id, 2).unwrap();
        if phase >= 1 {
            assert!(tx.record(id));
        }
        if phase == 2 {
            assert!(!tx.submit(
                id,
                SubmissionTicket {
                    epoch: GpuEpoch::next().unwrap(),
                    serial: 2
                }
            ));
        }
        if phase == 3 {
            assert!(tx.submit(id, SubmissionTicket { epoch, serial: 3 }));
        }
        assert!(tx.abort(id, &mut values));
        assert!(!tx.commit(id, &mut values));
        assert_eq!(values.committed(), Some(&1));
        assert_eq!(values.candidate(id), Some(&2));
        assert!(tx.saturated(view, cfg));
        assert!(!tx.saturated(
            TemporalViewId {
                registration_generation: 2,
                ..view
            },
            cfg
        ));
        assert!(tx.retire(id, &mut values));
        assert!(!tx.saturated(view, cfg));
    }
}
