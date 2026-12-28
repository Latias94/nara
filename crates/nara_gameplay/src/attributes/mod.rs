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
    for spec in &catalog.attributes {
        let base = actor
            .attributes
            .base
            .get(&spec.id)
            .ok_or(GameplayError::InvalidState)?;
        let modified = evaluate(spec, *base, &groups.remove(&spec.id).unwrap_or_default())?;
        current.insert(spec.id.clone(), modified);
    }
    if !groups.is_empty() {
        return Err(GameplayError::InvalidState);
    }
    actor.attributes.current = current;
    Ok(())
}

pub(crate) fn adjust_base(
    catalog: &GameplayCatalogAsset,
    actor: &mut GameplayActor,
    id: &AttributeId,
    amount: GameplayValue,
) -> Result<(), GameplayError> {
    let spec = catalog
        .attribute(id)
        .ok_or_else(|| GameplayError::UnknownReference {
            domain: "attribute",
            id: id.0.clone(),
        })?;
    if spec.min > spec.max {
        return Err(GameplayError::InvalidRange);
    }
    let base = actor
        .attributes
        .base
        .get_mut(id)
        .ok_or(GameplayError::InvalidState)?;
    *base = base.checked_add(amount)?.clamp(spec.min, spec.max);
    Ok(())
}
