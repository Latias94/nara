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
pub(crate) fn owns_attack(combat: &CombatState, attack: AttackId) -> bool {
    match attack.source {
        AttackSource::Local => combat
            .active_attack
            .as_ref()
            .is_some_and(|a| a.id == attack),
        AttackSource::External => combat
            .retired_external_through
            .is_none_or(|n| attack.activation_serial > n),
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
        let timeline = catalog.timeline(&a.ability_id)?;
        let mut observe = |w: &ActionWindow| {
            invuln |= w.kind == WindowKind::Invuln;
            armor |= w.kind == WindowKind::SuperArmor;
        };
        for id in &a.active_windows {
            observe(timeline.window(spec, id)?);
        }
        if a.cursor == spec.duration {
            timeline.final_windows(spec).for_each(observe);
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
    if through.source != AttackSource::External || !owns_attack(&actor.combat, through) {
        return Err(GameplayError::StaleRevision);
    }
    let revision = actor
        .revision
        .checked_add(1)
        .ok_or(GameplayError::Overflow)?;
    sim::bump(&mut state.revision)?;
    actor.revision = revision;
    actor.combat.retired_external_through = Some(through.activation_serial);
    actor.combat.consumed_hits.retain(|h| {
        h.attack.source == AttackSource::Local
            || h.attack.activation_serial > through.activation_serial
    });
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
    for count in [
        frame.hitboxes.len(),
        frame.hurtboxes.len(),
        frame.contacts.len(),
    ] {
        bound("frame records", count, GameplayLimits::MAX.max_records)?;
    }
    let mut frame = Projections::new(frame);
    frame.collect_defenses(catalog, state)?;
    sample(
        catalog,
        state,
        &frame,
        frozen,
        GameplayLimits::MAX.max_mutations_per_tick,
    )
}

pub(super) struct Strike<'a> {
    pub attack: AttackId,
    pub group: HitGroupId,
    pub pulse: u32,
    pub shape: HitShape,
    pub mask: CollisionMask,
    pub damage: &'a DamageSpec,
}
pub(crate) struct Projections<'a> {
    pub(super) defenses: BTreeMap<ActorKey, (bool, bool)>,
    pub(super) origins: &'a [(ActorKey, Position3)],
    pub(super) hitboxes: Vec<Strike<'a>>,
    pub(super) hurtboxes: Vec<HurtboxProjection>,
    contacts: &'a [HitContactProjection],
}
impl<'a> Projections<'a> {
    fn collect_defenses(
        &mut self,
        catalog: &GameplayCatalogAsset,
        state: &GameplayState,
    ) -> Result<(), GameplayError> {
        for (&key, actor) in &state.actors {
            if actor.combat.active_attack.is_some() {
                self.defenses.insert(key, defenses(catalog, &actor.combat)?);
            }
        }
        Ok(())
    }
    fn defense(&self, target: &GameplayActor) -> (bool, bool) {
        self.defenses
            .get(&target.key)
            .copied()
            .unwrap_or((target.combat.invuln, target.combat.super_armor))
    }

    pub(crate) fn new(frame: &'a CombatFrame) -> Self {
        Self {
            defenses: Default::default(),
            origins: &frame.origins,
            contacts: &frame.contacts,
            hurtboxes: frame.hurtboxes.clone(),
            hitboxes: frame
                .hitboxes
                .iter()
                .map(|h| Strike {
                    attack: h.attack,
                    group: h.group,
                    pulse: h.pulse,
                    shape: h.shape,
                    mask: h.mask,
                    damage: &h.damage,
                })
                .collect(),
        }
    }
}

fn x_interval(shape: HitShape) -> Result<(i64, i64), GameplayError> {
    shape.validate()?;
    let round = |x: SpatialUnits, r: SpatialUnits| {
        let x = i64::from(x.raw());
        let r = i64::from(r.raw());
        (x - r, x + r)
    };
    let bounds = |lo: SpatialUnits, hi: SpatialUnits| (i64::from(lo.raw()), i64::from(hi.raw()));
    Ok(match shape {
        HitShape::TwoD(HitShape2d::Circle { center, radius }) => round(center.x, radius),
        HitShape::ThreeD(HitShape3d::Sphere { center, radius }) => round(center.x, radius),
        HitShape::TwoD(HitShape2d::Aabb { min, max }) => bounds(min.x, max.x),
        HitShape::ThreeD(HitShape3d::Aabb { min, max }) => bounds(min.x, max.x),
    })
}

fn sweep<'a>(
    state: &GameplayState,
    frame: &Projections<'a>,
    frozen: &BTreeSet<ActorKey>,
    mut contact: impl FnMut(HitKey, &'a DamageSpec) -> Result<(), GameplayError>,
) -> Result<(), GameplayError> {
    let mut endpoints = Vec::new();
    for (i, h) in frame.hurtboxes.iter().enumerate() {
        actor(state, h.actor)?;
        let (lo, hi) = x_interval(h.shape)?;
        endpoints.extend([(lo, false, 0, i), (hi, true, 0, i)]);
    }
    for (i, h) in frame.hitboxes.iter().enumerate() {
        actor(state, h.attack.actor)?;
        let (lo, hi) = x_interval(h.shape)?;
        if !frozen.contains(&h.attack.actor) {
            endpoints.extend([(lo, false, 1, i), (hi, true, 1, i)]);
        }
    }
    // Starts precede ends at the same coordinate, so touching counts exactly once.
    endpoints.sort_unstable();
    let mut open = [BTreeSet::new(), BTreeSet::new()];
    let mut pairs = 0;
    for (_, end, side, i) in endpoints {
        if end {
            open[side].remove(&i);
            continue;
        }
        pairs += open[1 - side].len();
        bound(
            "collision pairs",
            pairs,
            GameplayLimits::MAX.max_collision_pairs,
        )?;
        for &j in &open[1 - side] {
            let (hit, hurt) = if side == 1 { (i, j) } else { (j, i) };
            let hit = &frame.hitboxes[hit];
            let hurt = &frame.hurtboxes[hurt];
            if hit.mask.overlaps(hurt.mask) && hit.shape.intersects(hurt.shape)? {
                contact(
                    HitKey {
                        attack: hit.attack,
                        group: hit.group,
                        pulse: hit.pulse,
                        target: hurt.actor,
                    },
                    hit.damage,
                )?;
            }
        }
        open[side].insert(i);
    }
    Ok(())
}

fn sample<'a>(
    catalog: &GameplayCatalogAsset,
    state: &GameplayState,
    frame: &Projections<'a>,
    frozen: &BTreeSet<ActorKey>,
    remaining: usize,
) -> Result<HitBatch, GameplayError> {
    use std::sync::Arc;
    check_binding(&state.binding, catalog)?;
    let mut hits = BTreeMap::new();
    let mut work = 0usize;
    let mut contact = |key: HitKey, damage: &'a DamageSpec| -> Result<(), GameplayError> {
        let source = actor(state, key.attack.actor)?;
        let target = actor(state, key.target)?;
        if frozen.contains(&source.key)
            || source.key == target.key
            || source.combat.consumed_hits.contains(&key)
        {
            return Ok(());
        }
        if !owns_attack(&source.combat, key.attack) {
            return Err(GameplayError::StaleRevision);
        }
        let (invuln, armor) = frame.defense(target);
        if invuln {
            return Ok(());
        }
        if let Some((prior, _)) = hits.insert(key, (damage, armor)) {
            if !std::ptr::eq(prior, damage) && prior != damage {
                return Err(GameplayError::InvalidState);
            }
            return Ok(());
        }
        // Each accepted hit spends at least one resolution, one write and one apply per reaction.
        work = work.saturating_add(2).saturating_add(damage.effects.len());
        bound("mutations per tick", work, remaining)?;
        if damage.amount < GameplayValue::ZERO {
            return Err(GameplayError::InvalidRange);
        }
        if catalog.attribute(&damage.attribute_id).is_none()
            || damage.effects.iter().any(|e| catalog.effect(e).is_none())
        {
            return Err(GameplayError::InvalidState);
        }
        Ok(())
    };
    sweep(state, frame, frozen, &mut contact)?;
    for c in frame.contacts {
        contact(c.key, &c.damage)?;
    }
    let mut shared = BTreeMap::new();
    let hits = hits
        .into_iter()
        .map(|(key, (damage, armor))| {
            let effects = shared
                .entry(damage.effects.as_slice())
                .or_insert_with(|| Arc::from(damage.effects.as_slice()));
            ResolvedHit {
                key,
                attribute_id: damage.attribute_id.clone(),
                damage: damage.amount,
                stagger: if armor { TickSpan(0) } else { damage.stagger },
                attacker_hitstop: damage.attacker_hitstop,
                target_hitstop: damage.target_hitstop,
                effects: Arc::clone(effects),
            }
        })
        .collect();
    Ok(HitBatch { hits })
}

/// Apply sampled damage and modifiers atomically. Full ticks also execute reactions.
pub fn resolve_hits(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    batch: &HitBatch,
    output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    let mut draft = sim::Draft::new(catalog, state)?;
    let empty = CombatFrame::default();
    let mut frame = Projections::new(&empty);
    frame.collect_defenses(catalog, state)?;
    draft.resolve_combat(batch, &frame)?;
    if !draft.output.hits.hits.is_empty() {
        sim::bump(&mut draft.state.revision)?;
    }
    check_state_budgets(&draft.state, catalog, GameplayLimits::MAX)?;
    *state = draft.state;
    output.hits.hits.extend(draft.output.hits.hits);
    output.events.extend(draft.output.events);
    Ok(())
}
impl sim::Draft<'_> {
    pub(crate) fn sample_combat(&self, frame: &Projections<'_>) -> Result<HitBatch, GameplayError> {
        sample(
            self.catalog,
            &self.state,
            frame,
            &self.frozen,
            self.remaining_mutations(),
        )
    }
    pub(crate) fn resolve_combat(
        &mut self,
        batch: &HitBatch,
        frame: &Projections<'_>,
    ) -> Result<(), GameplayError> {
        self.charge(batch.hits.len())?;
        let mut ordered: Vec<_> = batch.hits.iter().collect();
        ordered.sort_unstable_by_key(|h| h.key);
        if ordered
            .windows(2)
            .any(|p| p[0].key == p[1].key && p[0] != p[1])
        {
            return Err(GameplayError::InvalidState);
        }
        for hit in ordered {
            let key = hit.key;
            let target = actor(&self.state, key.target)?;
            let (invuln, armor) = frame.defense(target);
            if invuln || key.attack.actor == key.target {
                continue;
            }
            if hit.damage < GameplayValue::ZERO {
                return Err(GameplayError::InvalidRange);
            }
            let mut hit = hit.clone();
            if armor {
                hit.stagger = TickSpan(0);
            }
            let source = self.actor_mut(key.attack.actor)?;
            if !owns_attack(&source.combat, key.attack) {
                return Err(GameplayError::StaleRevision);
            }
            if !source.combat.consumed_hits.insert(key) {
                continue;
            }
            source.clock.pending_freeze = source.clock.pending_freeze.max(hit.attacker_hitstop);
            sim::bump(&mut source.revision)?;
            self.modify(
                key.target,
                &AttributeDelta {
                    attribute_id: hit.attribute_id.clone(),
                    amount: GameplayValue::ZERO.checked_sub(hit.damage)?,
                },
            )?;
            let target = self.actor_mut(key.target)?;
            target.combat.stagger_remaining = target.combat.stagger_remaining.max(hit.stagger);
            target.clock.pending_freeze = target.clock.pending_freeze.max(hit.target_hitstop);
            self.output.events.push(GameplayEvent::Hit(hit.clone()));
            self.output.hits.hits.push(hit);
        }
        Ok(())
    }
}
