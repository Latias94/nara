use crate::{AiError, AiRuntime};
use krisix::prelude::*;
use krisix_htn::prelude::*;
use std::{collections::BTreeMap, sync::Arc};

pub(crate) fn validate(
    brain: &CompiledBrain<'_>,
    domain: &CompiledDomain<'_>,
) -> Result<(), AiError> {
    let valid_slot =
        |v: FactValue| matches!(v, FactValue::Target(TargetKey::None | TargetKey::Slot(_)));
    for &task in domain.tasks() {
        let TaskDef::Primitive {
            action,
            default_target,
            target_fact,
            ..
        } = task
        else {
            continue;
        };
        let def = brain.action(action).ok_or(AiError::UnknownAction(action))?;
        let keyed = def
            .quota_pool
            .and_then(|id| brain.quota_pool(id))
            .is_some_and(|p| p.keyed_by_target_slot);
        if def.targeted != (target_fact.is_some() || default_target != TargetKey::None)
            || target_fact.is_none() && keyed && !valid_slot(FactValue::Target(default_target))
        {
            return Err(AiError::InvalidTarget(action));
        }
        if let Some(key) = target_fact {
            let fact = domain
                .facts()
                .get(key.0 as usize)
                .ok_or(AiError::InvalidTarget(action))?;
            if fact.kind != FactKind::Target
                || keyed
                    && (!valid_slot(fact.default)
                        || domain.effects().iter().any(|e| {
                            e.key == key && matches!(e.op,FactEffectOp::Set(v) if !valid_slot(v))
                        }))
            {
                return Err(AiError::InvalidTarget(action));
            }
        }
    }
    Ok(())
}
pub(crate) type Planner = HtnPlanner<'static, 'static>;
pub(crate) type SavedPlans = BTreeMap<AgentId, HtnSnapshot<'static>>;
#[derive(Default)]
pub(crate) struct Planners {
    pub live: BTreeMap<AgentId, Planner>,
    config: Option<(Arc<CompiledDomain<'static>>, PlannerLimits)>,
}
impl AiRuntime {
    /// Bind one bundle's domain. Each agent may start a different root task.
    pub fn configure_htn(
        &mut self,
        domain: Arc<CompiledDomain<'static>>,
        limits: PlannerLimits,
    ) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        validate(&self.brain, &domain)?;
        if self.planners.config.is_some() {
            return Err(AiError::InvalidConfiguration);
        }
        krisix_htn::planner::PlannerRequirements::compute(&domain, limits)?;
        self.planners.config = Some((domain, limits));
        self.published = None;
        Ok(())
    }
    pub fn planner(&self, id: AgentId) -> Option<&Planner> {
        self.planners.live.get(&id)
    }
    pub fn planner_mut(&mut self, id: AgentId) -> Result<&mut Planner, AiError> {
        let _fp = DeterministicFpGuard::enter();
        if !self.kernel.contains_agent(id) {
            return Err(AiError::InvalidConfiguration);
        }
        self.published = None;
        if !self.planners.live.contains_key(&id) {
            let p = self.planners.make(id)?;
            self.planners.live.insert(id, p);
        }
        self.planners
            .live
            .get_mut(&id)
            .ok_or(AiError::InvalidConfiguration)
    }
}
impl Planners {
    pub fn configured(&self) -> bool {
        self.config.is_some()
    }
    pub fn make(&self, id: AgentId) -> Result<Planner, AiError> {
        let (d, l) = self.config.as_ref().ok_or(AiError::InvalidConfiguration)?;
        Ok(HtnPlanner::new_shared(d.clone(), *l, id)?)
    }
    pub fn save_into(&self, slots: &mut SavedPlans) -> Result<(), AiError> {
        slots.retain(|id, _| self.live.contains_key(id));
        for (&id, p) in &self.live {
            p.capture(slots.entry(id).or_insert_with(|| p.alloc_snapshot()))?;
        }
        Ok(())
    }
    pub fn save(&self) -> Result<SavedPlans, AiError> {
        let mut slots = SavedPlans::new();
        self.save_into(&mut slots)?;
        Ok(slots)
    }
    pub fn submit(
        &mut self,
        tick: Tick,
        k: &mut Kernel<'_, '_>,
    ) -> Result<BTreeMap<AgentId, ActionProposal>, AiError> {
        let mut submitted = BTreeMap::new();
        for (&id, p) in &mut self.live {
            if let Some(wake) = p.step_plan(tick, p.limits().max_expansions).1 {
                k.push_extension_mandatory(wake)?;
            }
            if !p.is_active_step_in_flight()
                && let Some(s) = p.current_step()
            {
                let a = k
                    .brain()
                    .action(s.action)
                    .ok_or(AiError::UnknownAction(s.action))?;
                if let Some(proposal) = p.propose_current_step(a, UtilityValue::ONE, false)? {
                    k.push_external_proposal(proposal)?;
                    submitted.insert(id, proposal);
                }
            }
        }
        Ok(submitted)
    }
    pub fn prepare(
        &self,
        tick: Tick,
        k: &Kernel<'_, '_>,
        token: &PreparedCommit,
        submitted: &BTreeMap<AgentId, ActionProposal>,
    ) -> Result<Vec<PreparedHtnCommit>, AiError> {
        use StepCommitOutcome as O;
        self.live
            .iter()
            .map(|(&id, p)| {
                let outcome = if let Some(s) = submitted.get(&id) {
                    let a = k
                        .brain()
                        .action(s.action)
                        .ok_or(AiError::UnknownAction(s.action))?;
                    match k.prepared_verdict(token, id, a.channel)? {
                        Some(v) if v.accepted && v.action == s.action && v.target == s.target => {
                            O::AcceptedInFlight(
                                v.feedback_key.ok_or(AiError::InvalidConfiguration)?,
                            )
                        }
                        _ => O::Rejected,
                    }
                } else if let Some(key) = p.active_step_key() {
                    match k.prepared_exit(token, key)? {
                        Some(ExitReason::Success) => O::StepCompleted(key),
                        Some(_) => O::Cancelled(key),
                        None => O::None,
                    }
                } else {
                    O::None
                };
                Ok(p.prepare_commit(tick, outcome)?)
            })
            .collect()
    }
    pub fn publish(&mut self, tokens: Vec<PreparedHtnCommit>) {
        for (p, t) in self.live.values_mut().zip(tokens) {
            p.publish_commit(t);
        }
    }
    pub fn prepare_restore<'a>(
        &self,
        saved: &'a SavedPlans,
    ) -> Result<Vec<(Planner, PreparedHtnRestore<'a, 'static>)>, AiError> {
        saved
            .iter()
            .map(|(&id, s)| {
                let p = self.make(id)?;
                let t = p.prepare_restore(s)?;
                Ok((p, t))
            })
            .collect()
    }
    pub fn publish_restore(&mut self, prepared: Vec<(Planner, PreparedHtnRestore<'_, 'static>)>) {
        self.live = prepared
            .into_iter()
            .map(|(mut p, t)| {
                p.publish_restore(t);
                (p.agent(), p)
            })
            .collect();
    }
}
