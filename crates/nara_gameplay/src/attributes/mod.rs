use crate::*;
use std::cmp::Reverse;
use std::collections::BTreeMap;

pub fn evaluate(
    spec: &AttributeSpec,
    base: GameplayValue,
    modifiers: &[AppliedModifier],
) -> Result<GameplayValue, GameplayError> {
    let mut ordered: Vec<_> = modifiers
        .iter()
        .filter(|m| m.modifier.attribute_id == spec.id)
        .cloned()
        .collect();
    ModifierGroup::compile(&mut ordered)?.evaluate(spec, base)
}

/// Additions commute in i128. Multiplications must remain individually rounded
/// and checked in canonical order, including when a later override wins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ModifierGroup {
    add: i128,
    factors: Vec<GameplayValue>,
    replacement: Option<GameplayValue>,
    low: Option<GameplayValue>,
    high: Option<GameplayValue>,
}
impl ModifierGroup {
    fn compile(ordered: &mut [AppliedModifier]) -> Result<Self, GameplayError> {
        let key = |m: &AppliedModifier| {
            (
                m.modifier.op,
                Reverse(m.modifier.priority),
                m.source_actor,
                m.effect_instance_id,
                m.ordinal,
            )
        };
        ordered.sort_unstable_by_key(key);
        if ordered.windows(2).any(|w| key(&w[0]) == key(&w[1])) {
            return Err(GameplayError::InvalidState);
        }
        let mut group = Self::default();
        for applied in ordered {
            let m = &applied.modifier;
            match m.op {
                ModifierOp::Add => group.add += i128::from(m.value.raw()),
                ModifierOp::Multiply => group.factors.push(m.value),
                ModifierOp::Override => {
                    group.replacement.get_or_insert(m.value);
                }
                ModifierOp::Min => group.low = Some(group.low.map_or(m.value, |v| v.max(m.value))),
                ModifierOp::Max => {
                    group.high = Some(group.high.map_or(m.value, |v| v.min(m.value)))
                }
            }
        }
        Ok(group)
    }
    fn evaluate(
        &self,
        spec: &AttributeSpec,
        base: GameplayValue,
    ) -> Result<GameplayValue, GameplayError> {
        let sum = i128::from(base.raw()) + self.add;
        let mut value =
            GameplayValue::from_raw(i64::try_from(sum).map_err(|_| GameplayError::Overflow)?);
        for &factor in &self.factors {
            value = value.checked_mul(factor)?;
        }
        let low = spec.min.max(self.low.unwrap_or(spec.min));
        let high = spec.max.min(self.high.unwrap_or(spec.max));
        if low > high {
            return Err(GameplayError::InvalidRange);
        }
        Ok(self.replacement.unwrap_or(value).clamp(low, high))
    }
}

// Public maps allow edits without revision bumps. Compare the exact structural
// version in map order, ignoring timer-only refreshes.
#[derive(Debug, PartialEq, Eq)]
struct ModifierSource {
    key: EffectInstanceId,
    instance: EffectInstanceId,
    effect: EffectId,
    source: ActorKey,
    stacks: std::num::NonZeroU32,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AttributeAggregator {
    binding: ContentBinding,
    sources: Vec<ModifierSource>,
    groups: BTreeMap<AttributeId, ModifierGroup>,
}

pub(crate) fn index_matches(actor: &GameplayActor, catalog: &GameplayCatalogAsset) -> bool {
    actor.attributes.aggregator.as_ref().is_some_and(|cache| {
        cache.binding.catalog_digest == catalog.digest()
            && cache.binding.catalog_id == catalog.catalog_id
            && cache.binding.rules_version == catalog.rules_version
            && cache.sources.len() == actor.effects.len()
            && cache
                .sources
                .iter()
                .zip(&actor.effects)
                .all(|(source, (&key, effect))| {
                    source.key == key
                        && source.instance == effect.instance_id
                        && source.effect == effect.effect_id
                        && source.source == effect.source
                        && source.stacks == effect.stacks
                })
    })
}

pub fn recompute(
    catalog: &GameplayCatalogAsset,
    actor: &mut GameplayActor,
) -> Result<(), GameplayError> {
    if actor.attributes.base.len() != catalog.attributes.len() {
        return Err(GameplayError::InvalidState);
    }
    let index = AttributeAggregator::build(catalog, actor)?;
    actor.attributes.current = index.derive(catalog, &actor.attributes.base)?;
    actor.attributes.aggregator = Some(index.into());
    Ok(())
}

pub(crate) fn restore_indices(
    state: &mut GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<(), GameplayError> {
    for actor in state.actors.values_mut() {
        if !index_matches(actor, catalog) {
            recompute(catalog, actor)?;
        }
    }
    Ok(())
}
impl AttributeAggregator {
    pub(crate) fn build(
        catalog: &GameplayCatalogAsset,
        actor: &GameplayActor,
    ) -> Result<Self, GameplayError> {
        let mut groups: BTreeMap<&AttributeId, Vec<AppliedModifier>> = BTreeMap::new();
        let mut count = 0usize;
        for effect in actor.effects.values() {
            let spec = catalog
                .effect(&effect.effect_id)
                .ok_or(GameplayError::InvalidState)?;
            let copies = effect.stacks.get() as usize;
            count = count.saturating_add(spec.modifiers.len().saturating_mul(copies));
            bound("active modifiers", count, GameplayLimits::MAX.max_records)?;
            for (index, modifier) in spec.modifiers.iter().enumerate() {
                if !actor.attributes.base.contains_key(&modifier.attribute_id) {
                    return Err(GameplayError::InvalidState);
                }
                let group = groups.entry(&modifier.attribute_id).or_default();
                for stack in 0..copies {
                    group.push(AppliedModifier {
                        modifier: modifier.clone(),
                        source_actor: effect.source,
                        effect_instance_id: effect.instance_id,
                        ordinal: (stack * spec.modifiers.len() + index) as u32,
                    });
                }
            }
        }
        let mut index = BTreeMap::new();
        for (id, mut modifiers) in groups {
            index.insert(id.clone(), ModifierGroup::compile(&mut modifiers)?);
        }
        let sources = actor
            .effects
            .iter()
            .map(|(&key, e)| ModifierSource {
                key,
                instance: e.instance_id,
                effect: e.effect_id.clone(),
                source: e.source,
                stacks: e.stacks,
            })
            .collect();
        Ok(Self {
            binding: catalog.binding(),
            sources,
            groups: index,
        })
    }
    pub(crate) fn derive(
        &self,
        catalog: &GameplayCatalogAsset,
        bases: &BTreeMap<AttributeId, GameplayValue>,
    ) -> Result<BTreeMap<AttributeId, GameplayValue>, GameplayError> {
        let empty = ModifierGroup::default();
        let mut current = BTreeMap::new();
        for (id, base) in bases {
            let spec = catalog.attribute(id).ok_or(GameplayError::InvalidState)?;
            let modified = self
                .groups
                .get(id)
                .unwrap_or(&empty)
                .evaluate(spec, *base)?;
            current.insert(spec.id.clone(), modified);
        }
        Ok(current)
    }
}

impl sim::Draft<'_> {
    pub(crate) fn modify(
        &mut self,
        target: ActorKey,
        delta: &AttributeDelta,
    ) -> Result<(), GameplayError> {
        let id = &delta.attribute_id;
        let spec = self
            .catalog
            .attribute(id)
            .ok_or_else(|| GameplayError::UnknownReference {
                domain: "attribute",
                id: id.0.clone(),
            })?;
        if spec.min > spec.max {
            return Err(GameplayError::InvalidRange);
        }
        let base = self
            .actor_mut(target)?
            .attributes
            .base
            .get(id)
            .ok_or(GameplayError::InvalidState)?;
        let value = base.checked_add(delta.amount)?.clamp(spec.min, spec.max);
        self.write_attributes(target, [(id.clone(), value)].into())
    }

    pub(crate) fn recompute(&mut self, target: ActorKey) -> Result<(), GameplayError> {
        let index = AttributeAggregator::build(self.catalog, &self.state.actors[&target])?;
        self.actor_mut(target)?.attributes.aggregator = Some(index.into());
        self.write_attributes(target, BTreeMap::new())
    }

    /// Charge each touched attribute once, even when an override hides a base write.
    /// Emit only observable changes and publish both tables together after admission.
    pub(crate) fn write_attributes(
        &mut self,
        target: ActorKey,
        writes: BTreeMap<AttributeId, GameplayValue>,
    ) -> Result<(), GameplayError> {
        let actor = self
            .state
            .actors
            .get(&target)
            .ok_or(GameplayError::UnknownActor(target))?;
        // Modifiers are attribute-local. A base-only transaction evaluates just its writes.
        // An empty write set signals a modifier change, including removal of the last one.
        let bases = if writes.is_empty() {
            &actor.attributes.base
        } else {
            &writes
        };
        let mut changes = actor
            .attributes
            .aggregator
            .as_ref()
            .ok_or(GameplayError::InvalidState)?
            .derive(self.catalog, bases)?;
        changes.retain(|id, value| actor.attributes.current.get(id) != Some(value));
        let charge = writes.len()
            + changes
                .keys()
                .filter(|id| !writes.contains_key(*id))
                .count();
        self.charge(charge)?;
        let actor = self.actor_mut(target)?;
        sim::bump(&mut actor.revision)?;
        actor.attributes.base.extend(writes);
        actor.attributes.current.extend(changes.clone());
        self.output
            .events
            .extend(changes.into_iter().map(|(attribute, value)| {
                GameplayEvent::AttributeChanged {
                    actor: target,
                    attribute,
                    value,
                }
            }));
        Ok(())
    }
}
