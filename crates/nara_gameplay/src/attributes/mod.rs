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
        .collect();
    let key = |m: &&AppliedModifier| {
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
    let sum = ordered
        .iter()
        .filter(|m| m.modifier.op == ModifierOp::Add)
        .fold(i128::from(base.raw()), |a, m| {
            a + i128::from(m.modifier.value.raw())
        });
    let mut value =
        GameplayValue::from_raw(i64::try_from(sum).map_err(|_| GameplayError::Overflow)?);
    let mut replacement = None;
    let (mut low, mut high) = (spec.min, spec.max);
    for applied in ordered {
        let m = &applied.modifier;
        match m.op {
            ModifierOp::Add => (),
            ModifierOp::Multiply => value = value.checked_mul(m.value)?,
            ModifierOp::Override => {
                replacement.get_or_insert(m.value);
            }
            ModifierOp::Min => low = low.max(m.value),
            ModifierOp::Max => high = high.min(m.value),
        }
    }
    if low > high {
        return Err(GameplayError::InvalidRange);
    }
    Ok(replacement.unwrap_or(value).clamp(low, high))
}

pub fn recompute(
    catalog: &GameplayCatalogAsset,
    actor: &mut GameplayActor,
) -> Result<(), GameplayError> {
    if actor.attributes.base.len() != catalog.attributes.len() {
        return Err(GameplayError::InvalidState);
    }
    actor.attributes.current = derive(catalog, actor, &actor.attributes.base)?;
    Ok(())
}

pub(crate) fn derive(
    catalog: &GameplayCatalogAsset,
    actor: &GameplayActor,
    bases: &BTreeMap<AttributeId, GameplayValue>,
) -> Result<BTreeMap<AttributeId, GameplayValue>, GameplayError> {
    let mut groups: BTreeMap<&AttributeId, Vec<AppliedModifier>> = BTreeMap::new();
    let mut count = 0usize;
    for effect in actor.effects.values() {
        let spec = catalog
            .effect(&effect.effect_id)
            .ok_or(GameplayError::InvalidState)?;
        let copies = effect.stacks.get() as usize;
        count = count.saturating_add(spec.modifiers.len().saturating_mul(copies));
        sim::limit("active modifiers", GameplayLimits::MAX.max_records, count)?;
        for (index, modifier) in spec.modifiers.iter().enumerate() {
            if !bases.contains_key(&modifier.attribute_id) {
                continue;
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
    let mut current = BTreeMap::new();
    for (id, base) in bases {
        let spec = catalog.attribute(id).ok_or(GameplayError::InvalidState)?;
        let modified = evaluate(spec, *base, &groups.remove(&spec.id).unwrap_or_default())?;
        current.insert(spec.id.clone(), modified);
    }
    if !groups.is_empty() {
        return Err(GameplayError::InvalidState);
    }
    Ok(current)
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
        let mut changes = derive(self.catalog, actor, bases)?;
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
