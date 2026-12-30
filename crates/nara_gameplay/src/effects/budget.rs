//! Bounds for one application and the work it can leave behind. Assume all
//! clocks align and every conditional branch succeeds. A persistent child
//! starts a new tick of work, while an instant child runs in its parent's tick.
use crate::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Default)]
struct Expansion {
    apply: usize,
    expiry: usize,
    periodic: usize,
    records: usize,
    modifiers: usize,
}

impl Expansion {
    fn persistent(mut self, spec: &GameplayEffectSpec, change: usize) -> Self {
        if spec.duration == EffectDuration::Infinite {
            // Only explicit removal can trigger this chain.
            self = Self::default();
        } else {
            // The detach and immediate applications happen together. Any new
            // timers expire later, so reserve the larger of those two bounds.
            self.expiry = self.expiry.max(change.saturating_add(self.apply));
        }
        // Detach removes this instance and all its grants before spawning children.
        self.records = self.records.max(instance_records(spec));
        self
    }

    fn reserve_stacks(&mut self, spec: &GameplayEffectSpec, stacks: usize) {
        self.periodic = self.periodic.max(periodic(spec, stacks));
        self.modifiers = self
            .modifiers
            .max(spec.modifiers.len().saturating_mul(stacks));
    }

    fn add(&mut self, other: Self) {
        self.apply = self.apply.saturating_add(other.apply);
        self.expiry = self.expiry.saturating_add(other.expiry);
        self.periodic = self.periodic.saturating_add(other.periodic);
        self.records = self.records.saturating_add(other.records);
        self.modifiers = self.modifiers.saturating_add(other.modifiers);
    }

    fn check_scheduled(self, limits: GameplayLimits) -> Result<(), GameplayError> {
        sim::limit(
            "periodic mutations",
            limits.max_mutations_per_tick / 2,
            self.periodic,
        )?;
        sim::limit(
            "expiration and periodic mutations",
            limits.max_mutations_per_tick,
            self.expiry.saturating_add(self.periodic),
        )
    }
}

fn periodic(spec: &GameplayEffectSpec, stacks: usize) -> usize {
    if spec.period.is_some() {
        1usize.saturating_add(spec.periodic.len().saturating_mul(stacks))
    } else {
        0
    }
}

// Apply and detach each charge one operation, all grants, and at most one
// recomputed write per modified attribute, irrespective of stack count.
fn change(spec: &GameplayEffectSpec) -> usize {
    let attributes = spec
        .modifiers
        .iter()
        .map(|m| &m.attribute_id)
        .collect::<BTreeSet<_>>();
    1 + spec.grants.len() + attributes.len()
}

fn instance_records(spec: &GameplayEffectSpec) -> usize {
    // Repeated grants increment a single (tag, instance) entry.
    1 + spec.grants.iter().collect::<BTreeSet<_>>().len()
}

#[derive(Default)]
struct Costs<'a> {
    memo: BTreeMap<&'a EffectId, Expansion>,
    groups: Option<BTreeMap<&'a str, BTreeMap<i32, usize>>>,
    pending: Vec<(&'a GameplayEffectSpec, bool)>,
}

impl<'a> Costs<'a> {
    fn displacement(
        &mut self,
        catalog: &'a GameplayCatalogSpec,
        spec: &GameplayEffectSpec,
    ) -> usize {
        let Some(StackingPolicy::ReplaceStrongest { group, strength }) = &spec.stacking else {
            return 0;
        };
        let groups = self.groups.get_or_insert_with(|| {
            let mut groups = BTreeMap::new();
            for other in &catalog.effects {
                if let Some(StackingPolicy::ReplaceStrongest { group, strength }) = &other.stacking
                {
                    let members = groups.entry(group.as_str()).or_insert_with(BTreeMap::new);
                    let cost = members.entry(*strength).or_insert(0usize);
                    *cost = (*cost).max(change(other));
                }
            }
            // Equal strength keeps the incumbent. Each entry reserves only the
            // most expensive detach among strictly weaker members of its group.
            for members in groups.values_mut() {
                let mut weaker = 0;
                for cost in members.values_mut() {
                    let next = weaker.max(*cost);
                    *cost = weaker;
                    weaker = next;
                }
            }
            groups
        });
        groups[group.as_str()][strength]
    }

    // The catalog is acyclic but may contain arbitrarily long deferred chains.
    // Walk only reachable nodes, once per admission, counting every repeated edge.
    fn expansion(
        &mut self,
        catalog: &'a GameplayCatalogSpec,
        root: &'a GameplayEffectSpec,
    ) -> Result<Expansion, GameplayError> {
        self.pending.push((root, false));
        while let Some((spec, expanded)) = self.pending.pop() {
            if self.memo.contains_key(&spec.id) {
                continue;
            }
            if !expanded && !spec.on_expire.is_empty() {
                self.pending.push((spec, true));
                for id in &spec.on_expire {
                    let child = catalog.effect(id).ok_or(GameplayError::InvalidState)?;
                    self.pending.push((child, false));
                }
                continue;
            }
            let mut cost = Expansion::default();
            for id in &spec.on_expire {
                cost.add(self.memo[id]);
            }
            let change = change(spec);
            let apply = change.saturating_add(spec.on_apply.len());
            if spec.duration == EffectDuration::Instant {
                cost.apply = cost.apply.saturating_add(apply);
            } else {
                if spec.duration == EffectDuration::Infinite && !spec.on_expire.is_empty() {
                    sim::limit(
                        "removal mutations",
                        GameplayLimits::MAX.max_mutations_per_tick,
                        change.saturating_add(cost.apply),
                    )?;
                }
                cost = cost.persistent(spec, change);
                cost.reserve_stacks(spec, 1);
                cost.apply = apply.saturating_add(self.displacement(catalog, spec));
            }
            self.memo.insert(&spec.id, cost);
        }
        Ok(self.memo[&root.id])
    }
}

#[cfg(any(
    feature = "cooked",
    all(
        feature = "authoring",
        any(target_os = "linux", target_os = "macos", windows)
    )
))]
pub(crate) fn validate_expansions(catalog: &GameplayCatalogSpec) -> Result<(), GameplayError> {
    let mut costs = Costs::default();
    for spec in &catalog.effects {
        let cost = costs.expansion(catalog, spec)?;
        if spec.duration == EffectDuration::Instant {
            sim::limit(
                "instant mutations",
                GameplayLimits::MAX.max_mutations_per_tick,
                cost.apply,
            )?;
        }
        cost.check_scheduled(GameplayLimits::MAX)?;
    }
    Ok(())
}

pub(crate) fn check_pending(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
    limits: GameplayLimits,
    records: usize,
) -> Result<(), GameplayError> {
    let mut costs = Costs::default();
    let mut total = Expansion {
        records,
        ..Default::default()
    };
    for actor in state.actors.values() {
        total.modifiers = 0;
        for effect in actor.effects.values() {
            let spec = catalog
                .effect(&effect.effect_id)
                .ok_or(GameplayError::InvalidState)?;
            let stacks = effect.stacks.get() as usize;
            let mut cost = if spec.on_expire.is_empty() || spec.duration == EffectDuration::Infinite
            {
                Expansion::default().persistent(spec, change(spec))
            } else {
                costs.expansion(catalog, spec)?
            };
            cost.reserve_stacks(spec, stacks);
            // The current instance and grants are already in the record count.
            cost.records = cost.records.saturating_sub(instance_records(spec));
            total.add(cost);
            total.check_scheduled(limits)?;
            sim::limit("state records", limits.max_records, total.records)?;
            sim::limit("active modifiers", limits.max_records, total.modifiers)?;
        }
    }
    Ok(())
}
