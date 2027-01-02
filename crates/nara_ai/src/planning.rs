use crate::{AiError, AiRuntime};
use krisix::prelude::*;
use krisix_htn::prelude::*;
use std::{collections::BTreeMap, sync::Arc};

pub(crate) fn validate(
    brain: &CompiledBrain<'_>,
    domain: &CompiledDomain<'_>,
) -> Result<(), AiError> {
    let non_slot_targets =
        std::cell::LazyCell::new(|| possible_invalid_targets(domain, QuotaKeying::ByTargetSlot));
    let non_vantage_targets =
        std::cell::LazyCell::new(|| possible_invalid_targets(domain, QuotaKeying::ByVantageCell));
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
        let slot_keyed = def
            .quota_bindings
            .iter()
            .filter_map(|id| brain.quota_pool(id))
            .any(|p| {
                matches!(
                    p.keying,
                    QuotaKeying::ByTargetSlot | QuotaKeying::ByGroupAndSlot
                )
            });
        let vantage_keyed = def
            .quota_bindings
            .iter()
            .filter_map(|id| brain.quota_pool(id))
            .any(|p| {
                matches!(
                    p.keying,
                    QuotaKeying::ByVantageCell | QuotaKeying::ByGroupAndVantageCell
                )
            });
        if def.targeted != (target_fact.is_some() || default_target != TargetKey::None)
            || target_fact.is_none()
                && ((slot_keyed && !QuotaKeying::ByTargetSlot.accepts_target(default_target))
                    || (vantage_keyed
                        && !QuotaKeying::ByVantageCell.accepts_target(default_target)))
        {
            return Err(AiError::InvalidTarget(action));
        }
        if let Some(key) = target_fact {
            let fact = domain
                .facts()
                .get(key.0 as usize)
                .ok_or(AiError::InvalidTarget(action))?;
            if fact.kind != FactKind::Target
                || (slot_keyed && non_slot_targets[usize::from(key.0)])
                || (vantage_keyed && non_vantage_targets[usize::from(key.0)])
            {
                return Err(AiError::InvalidTarget(action));
            }
        }
    }
    Ok(())
}

// A keyed quota permits an unset dynamic target. Propagate every other target
// disallowed by `rule` through the bound domain's typed copies, visiting cycles once.
fn possible_invalid_targets(domain: &CompiledDomain<'_>, rule: QuotaKeying) -> Vec<bool> {
    let disallowed = |v| {
        matches!(
            v,
            FactValue::Target(t) if t != TargetKey::None && !rule.accepts_target(t)
        )
    };
    let mut invalid: Vec<_> = domain
        .facts()
        .iter()
        .map(|f| disallowed(f.default))
        .collect();
    let mut copies = vec![Vec::new(); invalid.len()];
    for effect in domain.effects() {
        let dst = usize::from(effect.key.0);
        match effect.op {
            FactEffectOp::Set(value) => invalid[dst] |= disallowed(value),
            FactEffectOp::CopyFact(src) => copies[usize::from(src.0)].push(dst),
            _ => {}
        }
    }
    let mut pending: Vec<_> = (0..invalid.len()).filter(|&i| invalid[i]).collect();
    while let Some(src) = pending.pop() {
        for &dst in &copies[src] {
            if !invalid[dst] {
                invalid[dst] = true;
                pending.push(dst);
            }
        }
    }
    invalid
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
    pub fn identity(&self) -> Option<[u8; 32]> {
        let (domain, l) = self.config.as_ref()?;
        let mut h = krisix::snapshot::CanonicalHasher::new(b"nara.ai.htn.v1");
        h.update(&domain.hash());
        h.update(&l.max_depth.to_le_bytes());
        h.update(&l.max_frames.to_le_bytes());
        h.update(&l.max_facts.to_le_bytes());
        h.update(&l.max_expansions.to_le_bytes());
        h.update(&l.max_plan_steps.to_le_bytes());
        h.update(&l.max_undo_entries.to_le_bytes());
        Some(h.finalize())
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
    ) -> Result<BTreeMap<AgentId, PlanStep>, AiError> {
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
                    submitted.insert(id, s);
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
        submitted: &BTreeMap<AgentId, PlanStep>,
    ) -> Result<Vec<PreparedHtnCommit>, AiError> {
        self.live
            .iter()
            .map(|(&id, p)| {
                let outcome =
                    p.resolve_step_commit_outcome(k, token, submitted.get(&id).copied())?;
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
