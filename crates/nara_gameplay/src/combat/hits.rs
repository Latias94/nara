use crate::*;
use std::collections::{BTreeMap, BTreeSet};

impl HitShape {
    pub fn validate(self) -> Result<(), GameplayError> {
        match self {
            Self::TwoD(s) => s.validate(),
            Self::ThreeD(s) => s.validate(),
        }
    }
    pub fn intersects(self, other: Self) -> Result<bool, GameplayError> {
        match (self, other) {
            (Self::TwoD(a), Self::TwoD(b)) => a.intersects(b),
            (Self::ThreeD(a), Self::ThreeD(b)) => a.intersects(b),
            _ => {
                self.validate()?;
                other.validate()?;
                Ok(false)
            }
        }
    }
    pub fn translated(self, origin: Position3) -> Result<Self, GameplayError> {
        self.validate()?;
        let offset = Position2 {
            x: origin.x,
            y: origin.y,
        };
        Ok(match self {
            Self::TwoD(HitShape2d::Circle { center, radius }) => Self::TwoD(HitShape2d::Circle {
                center: center.translated(offset)?,
                radius,
            }),
            Self::TwoD(HitShape2d::Aabb { min, max }) => Self::TwoD(HitShape2d::Aabb {
                min: min.translated(offset)?,
                max: max.translated(offset)?,
            }),
            Self::ThreeD(HitShape3d::Sphere { center, radius }) => {
                Self::ThreeD(HitShape3d::Sphere {
                    center: center.translated(origin)?,
                    radius,
                })
            }
            Self::ThreeD(HitShape3d::Aabb { min, max }) => Self::ThreeD(HitShape3d::Aabb {
                min: min.translated(origin)?,
                max: max.translated(origin)?,
            }),
        })
    }
}

fn actor(state: &GameplayState, key: ActorKey) -> Result<&GameplayActor, GameplayError> {
    state
        .actors
        .get(&key)
        .ok_or(GameplayError::UnknownActor(key))
}
// Sweeps may originate outside the ability timeline. A completed local
// activation must never regain its hit keys through a late projection.
fn stale(combat: &CombatState, attack: AttackId) -> bool {
    match &combat.active_attack {
        Some(a) => a.id != attack,
        None => {
            combat.activation_serial != 0 && attack.activation_serial <= combat.activation_serial
        }
    }
}

fn defenses(
    catalog: &GameplayCatalogAsset,
    combat: &CombatState,
) -> Result<(bool, bool), GameplayError> {
    let (mut invuln, mut armor) = (combat.invuln, combat.super_armor);
    if let Some(a) = &combat.active_attack {
        let spec = catalog
            .ability(&a.ability_id)
            .ok_or(GameplayError::InvalidState)?;
        for w in &spec.windows {
            // The last sample survives a duration exit for this resolution only.
            if a.active_windows.contains(&w.id)
                || (a.cursor == spec.duration && w.end == spec.duration)
            {
                invuln |= w.kind == WindowKind::Invuln;
                armor |= w.kind == WindowKind::SuperArmor;
            }
        }
    }
    Ok((invuln, armor))
}

/// Retire completed external sweeps in serial order. The persisted activation
/// watermark prevents a late contact from recreating a retired hit.
pub fn retire_sweeps_through(
    state: &mut GameplayState,
    through: AttackId,
) -> Result<(), GameplayError> {
    let actor = state
        .actors
        .get_mut(&through.actor)
        .ok_or(GameplayError::UnknownActor(through.actor))?;
    if actor.combat.active_attack.is_some()
        || through.activation_serial <= actor.combat.activation_serial
    {
        return Err(GameplayError::StaleRevision);
    }
    let revision = actor
        .revision
        .checked_add(1)
        .ok_or(GameplayError::Overflow)?;
    sim::bump(&mut state.revision)?;
    actor.revision = revision;
    actor.combat.activation_serial = through.activation_serial;
    actor
        .combat
        .consumed_hits
        .retain(|h| h.attack.activation_serial > through.activation_serial);
    Ok(())
}

/// Sample a standalone snapshot. For an advanced clock use the ActorStep
/// returned by advance_clock to identify even the last frozen tick.
pub fn sample_hits(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    frame: &CombatFrame,
) -> Result<HitBatch, GameplayError> {
    let frozen = state
        .actors
        .values()
        .filter(|a| a.clock.remaining.0 > 0)
        .map(|a| a.key)
        .collect();
    sample_with_frozen(catalog, state, frame, &frozen)
}

pub fn sample_with_frozen(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    frame: &CombatFrame,
    frozen: &BTreeSet<ActorKey>,
) -> Result<HitBatch, GameplayError> {
    sim::validate_binding(catalog, state)?;
    let mut hits = BTreeMap::new();
    let mut contact = |key: HitKey, damage: &DamageSpec| -> Result<(), GameplayError> {
        let source = actor(state, key.attack.actor)?;
        let target = actor(state, key.target)?;
        if frozen.contains(&source.key)
            || source.key == target.key
            || source.combat.consumed_hits.contains(&key)
        {
            return Ok(());
        }
        if stale(&source.combat, key.attack) {
            return Err(GameplayError::StaleRevision);
        }
        let (invuln, armor) = defenses(catalog, &target.combat)?;
        if invuln {
            return Ok(());
        }
        if damage.amount < GameplayValue::ZERO {
            return Err(GameplayError::InvalidRange);
        }
        if catalog.attribute(&damage.attribute_id).is_none()
            || damage.effects.iter().any(|e| catalog.effect(e).is_none())
        {
            return Err(GameplayError::InvalidState);
        }
        let hit = ResolvedHit {
            key,
            attribute_id: damage.attribute_id.clone(),
            damage: damage.amount,
            stagger: if armor { TickSpan(0) } else { damage.stagger },
            attacker_hitstop: damage.attacker_hitstop,
            target_hitstop: damage.target_hitstop,
            effects: damage.effects.clone(),
        };
        // One pulse has one payload, even if multiple shapes or sweeps confirm it.
        match hits.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(hit);
            }
            std::collections::btree_map::Entry::Occupied(slot) if slot.get() != &hit => {
                return Err(GameplayError::InvalidState);
            }
            _ => (),
        }
        sim::limit(
            "hits",
            GameplayLimits::MAX.max_mutations_per_tick,
            hits.len(),
        )
    };
    for hurt in &frame.hurtboxes {
        actor(state, hurt.actor)?;
        hurt.shape.validate()?;
    }
    for hit in &frame.hitboxes {
        actor(state, hit.attack.actor)?;
        hit.shape.validate()?;
        if frozen.contains(&hit.attack.actor) {
            continue;
        }
        for hurt in &frame.hurtboxes {
            if hit.mask.overlaps(hurt.mask) && hit.shape.intersects(hurt.shape)? {
                contact(
                    HitKey {
                        attack: hit.attack,
                        group: hit.group,
                        pulse: hit.pulse,
                        target: hurt.actor,
                    },
                    &hit.damage,
                )?;
            }
        }
    }
    for c in &frame.contacts {
        contact(c.key, &c.damage)?;
    }
    Ok(HitBatch {
        hits: hits.into_values().collect(),
    })
}

fn resolve(
    catalog: Option<&GameplayCatalogAsset>,
    state: &mut GameplayState,
    batch: &HitBatch,
    output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    sim::limit(
        "hits",
        GameplayLimits::MAX.max_mutations_per_tick,
        batch.hits.len(),
    )?;
    let mut ordered: Vec<_> = batch.hits.iter().collect();
    ordered.sort_unstable_by_key(|h| h.key);
    if ordered
        .windows(2)
        .any(|pair| pair[0].key == pair[1].key && pair[0] != pair[1])
    {
        return Err(GameplayError::InvalidState);
    }
    let mut ledger_size: usize = state
        .actors
        .values()
        .map(|a| a.combat.consumed_hits.len())
        .sum();
    for hit in ordered {
        let key = hit.key;
        let target = actor(state, key.target)?;
        if target.combat.invuln || key.attack.actor == key.target {
            continue;
        }
        if hit.damage < GameplayValue::ZERO {
            return Err(GameplayError::InvalidRange);
        }
        let mut hit = hit.clone();
        if target.combat.super_armor {
            hit.stagger = TickSpan(0);
        }
        let source = state
            .actors
            .get_mut(&key.attack.actor)
            .ok_or(GameplayError::UnknownActor(key.attack.actor))?;
        if stale(&source.combat, key.attack) {
            return Err(GameplayError::StaleRevision);
        }
        if !source.combat.consumed_hits.insert(key) {
            continue;
        }
        ledger_size += 1;
        sim::limit("hit ledger", GameplayLimits::MAX.max_records, ledger_size)?;
        source.clock.pending_freeze = source.clock.pending_freeze.max(hit.attacker_hitstop);
        sim::bump(&mut source.revision)?;
        let target = state
            .actors
            .get_mut(&key.target)
            .ok_or(GameplayError::UnknownActor(key.target))?;
        if let Some(catalog) = catalog {
            attributes::adjust_base(
                catalog,
                target,
                &hit.attribute_id,
                GameplayValue::ZERO.checked_sub(hit.damage)?,
            )?;
            attributes::recompute(catalog, target)?;
        } else {
            // The standalone projection API has no catalog or modifier table.
            for values in [&mut target.attributes.base, &mut target.attributes.current] {
                let value = values
                    .get_mut(&hit.attribute_id)
                    .ok_or(GameplayError::InvalidState)?;
                *value = value.checked_sub(hit.damage)?;
            }
        }
        target.combat.stagger_remaining = target.combat.stagger_remaining.max(hit.stagger);
        target.clock.pending_freeze = target.clock.pending_freeze.max(hit.target_hitstop);
        sim::bump(&mut target.revision)?;
        output.events.push(GameplayEvent::Hit(hit.clone()));
        output.hits.hits.push(hit);
    }
    Ok(())
}

/// Apply an already sampled batch without catalog rules. This entry point
/// subtracts raw damage from both projections. Use step_tick for clamping,
/// active modifiers, and follow-up effects.
pub fn resolve_hits(
    state: &mut GameplayState,
    batch: &HitBatch,
    output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    let mut next = state.clone();
    let mut staged = GameplayTickOutput::default();
    resolve(None, &mut next, batch, &mut staged)?;
    if !staged.hits.hits.is_empty() {
        sim::bump(&mut next.revision)?;
    }
    *state = next;
    output.hits.hits.extend(staged.hits.hits);
    output.events.extend(staged.events);
    Ok(())
}

impl sim::Draft<'_> {
    pub(crate) fn sample_combat(&self, frame: &CombatFrame) -> Result<HitBatch, GameplayError> {
        sample_with_frozen(self.catalog, &self.state, frame, &self.frozen)
    }
    pub(crate) fn resolve_combat(&mut self, batch: &HitBatch) -> Result<(), GameplayError> {
        self.charge(batch.hits.len())?;
        resolve(Some(self.catalog), &mut self.state, batch, &mut self.output)
    }
}
