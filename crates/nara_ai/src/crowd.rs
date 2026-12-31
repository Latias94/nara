use crate::*;
use krisix::prelude::*;
use krisix_crowd::prelude::*;
use std::{collections::BTreeMap, sync::Arc};

/// The sole movement authority for crowd units. Velocities are world units per second.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CrowdMotion {
    pub position: [f32; 2],
    pub velocity: [f32; 2],
}
impl CrowdMotion {
    pub(crate) fn valid(self) -> bool {
        self.position
            .into_iter()
            .chain(self.velocity)
            .all(f32::is_finite)
    }
}
#[derive(Clone, Default, Debug, PartialEq)]
pub struct CrowdKinematics(pub(crate) BTreeMap<CrowdUnitId, CrowdMotion>);
impl CrowdKinematics {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (CrowdUnitId, CrowdMotion)> + '_ {
        self.0.iter().map(|(&id, &m)| (id, m))
    }
    pub fn get(&self, id: CrowdUnitId) -> Option<CrowdMotion> {
        self.0.get(&id).copied()
    }
    pub(crate) fn prepare_restore(&self) -> Result<(), AiError> {
        if self.0.values().any(|m| !m.valid()) {
            return Err(AiError::InvalidSnapshot);
        }
        Ok(())
    }
    pub(crate) fn publish_restore(&mut self, prepared: Self) {
        *self = prepared;
    }
}
impl CrowdWorldView for AiReadView {
    fn read_unit_input(
        &self,
        id: CrowdUnitId,
        _: CrowdGroup,
        key: InputKey,
    ) -> Result<NormalizedScore, CrowdError> {
        self.unit_inputs
            .get(&(id, key))
            .copied()
            .ok_or(CrowdError::InvalidInput)
    }
}
pub struct CrowdAiWorld {
    pub(crate) world: CrowdWorld<'static>,
    pub(crate) motion: CrowdKinematics,
    #[cfg(test)]
    pub(crate) panic_worker: Option<usize>,
    #[cfg(test)]
    pub(crate) invalid_worker: Option<usize>,
    batches: Vec<CrowdBatchOutput<'static>>,
    pub(crate) delta_seconds: f32,
}
impl CrowdAiWorld {
    pub fn new(
        config: Arc<CompiledCrowdConfig<'static>>,
        limits: CrowdWorldConfig,
        workers: usize,
        delta_seconds: f32,
    ) -> Result<Self, AiError> {
        let _fp = DeterministicFpGuard::enter();
        if workers == 0 || !delta_seconds.is_finite() || delta_seconds <= 0. {
            return Err(AiError::InvalidConfiguration);
        }
        let world = CrowdWorld::new_shared(config, limits)?;
        let batches = (0..workers)
            .map(|_| world.alloc_batch_output(limits.page_count().div_ceil(workers)))
            .collect();
        Ok(Self {
            world,
            motion: Default::default(),
            #[cfg(test)]
            panic_worker: None,
            #[cfg(test)]
            invalid_worker: None,
            batches,
            delta_seconds,
        })
    }
    pub fn world(&self) -> &CrowdWorld<'static> {
        &self.world
    }
    pub fn kinematics(&self) -> &CrowdKinematics {
        &self.motion
    }
    pub fn set_velocity(&mut self, id: CrowdUnitId, velocity: [f32; 2]) -> Result<(), AiError> {
        if !velocity.into_iter().all(f32::is_finite) {
            return Err(CrowdError::InvalidInput.into());
        }
        self.motion
            .0
            .get_mut(&id)
            .ok_or(CrowdError::InvalidInput)?
            .velocity = velocity;
        Ok(())
    }
    pub fn spawn_units(
        &mut self,
        mut units: Vec<(CrowdUnitId, CrowdGroup, CrowdArchetypeId, CrowdMotion)>,
    ) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        units.sort_unstable_by_key(|u| u.0);
        if units.iter().any(|u| !u.3.valid()) {
            return Err(CrowdError::InvalidInput.into());
        }
        self.world.spawn_units(
            &units
                .iter()
                .map(|&(id, g, a, _)| (id, g, a))
                .collect::<Vec<_>>(),
        )?;
        self.motion
            .0
            .extend(units.into_iter().map(|(id, _, _, m)| (id, m)));
        Ok(())
    }
    pub fn despawn_units(&mut self, ids: &mut [CrowdUnitId]) -> Result<usize, AiError> {
        let _fp = DeterministicFpGuard::enter();
        ids.sort_unstable();
        let n = self.world.despawn_units(ids)?;
        for id in ids {
            self.motion.0.remove(id);
        }
        Ok(n)
    }
    pub(crate) fn run(&mut self, tick: Tick, view: &AiReadView) -> Result<(), AiError> {
        let plan = self.world.plan_tick(tick)?;
        let world = &self.world;
        let count = self.batches.len();
        crate::runtime::run_workers(&mut self.batches, |w, batch| {
            world.run_batch(
                &plan,
                plan.worker_range(w, count),
                view,
                SimdMode::Auto,
                batch,
            )?;
            #[cfg(test)]
            if !plan.worker_range(w, count).is_empty() {
                assert_ne!(self.panic_worker, Some(w), "injected worker failure");
                if self.invalid_worker == Some(w) {
                    return Err(CrowdError::InvalidInput.into());
                }
            }
            Ok(())
        })?;
        let token = self.world.prepare_commit(&plan, &self.batches)?;
        let step = |m: &CrowdMotion| {
            [
                m.position[0] + m.velocity[0] * self.delta_seconds,
                m.position[1] + m.velocity[1] * self.delta_seconds,
            ]
        };
        if self
            .motion
            .0
            .values()
            .any(|m| !step(m).into_iter().all(f32::is_finite))
        {
            return Err(CrowdError::InvalidInput.into());
        }
        self.world.publish_commit(token, &self.batches);
        for m in self.motion.0.values_mut() {
            m.position = step(m);
        }
        Ok(())
    }
    /// Include retained executions alongside accepted replacements. The lowest
    /// matching channel wins for each commander, independent of worker order.
    pub(crate) fn prepare_orders(
        &self,
        k: &Kernel<'_, '_>,
        prepared: &PreparedCommit,
    ) -> Result<BTreeMap<AgentId, CrowdGroupOrder>, AiError> {
        let commanders: std::collections::BTreeSet<_> = self
            .world
            .units_by_id()
            .filter_map(|u| match u.group {
                CrowdGroup::Regiment(id) => Some(id),
                CrowdGroup::Independent => None,
            })
            .collect();
        let mut slots = BTreeMap::new();
        for slot in k.committed_slots() {
            if commanders.contains(&slot.key.agent)
                && k.prepared_exit(prepared, slot.key)?.is_none()
            {
                slots.insert((slot.key.agent, slot.key.channel), slot.action);
            }
        }
        for v in k.prepared_verdicts(prepared)? {
            if v.is_accepted() && commanders.contains(&v.agent) {
                slots.insert((v.agent, v.channel), v.action);
            }
        }
        let mut orders = BTreeMap::new();
        for ((id, _), action_id) in slots {
            let action = CrowdActionId(action_id.0);
            if self.world.compiled_config().action(action).is_some()
                && let Some(a) = k.brain().action(action_id)
            {
                orders.entry(id).or_insert(CrowdGroupOrder {
                    action,
                    priority: a.priority,
                    utility: UtilityValue::ONE,
                });
            }
        }
        if orders.len() > self.world.config().max_group_orders {
            return Err(CrowdError::CapacityExceeded.into());
        }
        Ok(orders)
    }
    pub(crate) fn publish_orders(
        &mut self,
        orders: BTreeMap<AgentId, CrowdGroupOrder>,
    ) -> Result<(), AiError> {
        while let Some(&(id, _)) = self.world.group_orders().last() {
            self.world.clear_group_order(id);
        }
        for (id, o) in orders {
            self.world.set_group_order(id, o)?;
        }
        Ok(())
    }
}
impl AiRuntime {
    pub fn attach_crowd(&mut self, world: CrowdAiWorld) -> Result<(), AiError> {
        if self.crowd.is_some() {
            return Err(AiError::InvalidConfiguration);
        }
        self.crowd = Some(world);
        self.published = None;
        Ok(())
    }
    pub fn crowd(&self) -> Option<&CrowdAiWorld> {
        self.crowd.as_ref()
    }
    pub fn crowd_mut(&mut self) -> Option<CrowdEdit<'_>> {
        self.published = None;
        if let Err(e) = self.drain_retired() {
            self.fault = Some(e);
            return None;
        }
        self.crowd.as_mut().map(CrowdEdit)
    }
}

/// Borrow the live crowd without allowing replacement of its page pool.
pub struct CrowdEdit<'a>(&'a mut CrowdAiWorld);
impl std::ops::Deref for CrowdEdit<'_> {
    type Target = CrowdAiWorld;
    fn deref(&self) -> &Self::Target {
        self.0
    }
}
impl CrowdEdit<'_> {
    pub fn set_velocity(&mut self, id: CrowdUnitId, velocity: [f32; 2]) -> Result<(), AiError> {
        self.0.set_velocity(id, velocity)
    }
    pub fn spawn_units(
        &mut self,
        units: Vec<(CrowdUnitId, CrowdGroup, CrowdArchetypeId, CrowdMotion)>,
    ) -> Result<(), AiError> {
        self.0.spawn_units(units)
    }
    pub fn despawn_units(&mut self, ids: &mut [CrowdUnitId]) -> Result<usize, AiError> {
        self.0.despawn_units(ids)
    }
}
