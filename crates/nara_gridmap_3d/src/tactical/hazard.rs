use super::*;
use nara_core::Vec2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SurfaceHazardKind {
    Fire,
    Oil,
    Water,
    Smoke,
    Ice,
    Scorched,
}

/// One simulation step is one turn or one fixed time quantum chosen by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SurfaceHazard {
    pub kind: SurfaceHazardKind,
    pub intensity: u8,
    pub remaining_turns: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HazardPropagationRules {
    pub fire_turns: u32,
    pub smoke_turns: u32,
    pub scorched_turns: u32,
    /// Minimum wind projection onto a unit neighbor direction. Calm air never spreads embers.
    pub wind_threshold: f32,
    pub wind_intensity_loss: u8,
    pub max_height_difference: u32,
}
impl Default for HazardPropagationRules {
    fn default() -> Self {
        Self {
            fire_turns: 3,
            smoke_turns: 2,
            scorched_turns: 5,
            wind_threshold: 0.75,
            wind_intensity_loss: 1,
            max_height_difference: 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HazardIntent {
    Particles(TacticalSpanId, SurfaceHazardKind),
    ScorchDecal(TacticalSpanId),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HazardChange {
    pub span: TacticalSpanId,
    pub before: Option<SurfaceHazard>,
    pub after: Option<SurfaceHazard>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HazardStepDelta {
    pub changes: Vec<HazardChange>,
    /// One-shot effects only on entry. Retire persistent effects from changes.
    pub intents: Vec<HazardIntent>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfaceHazardField {
    cells: BTreeMap<TacticalSpanId, SurfaceHazard>,
}

impl SurfaceHazardField {
    pub fn get(&self, span: TacticalSpanId) -> Option<SurfaceHazard> {
        self.cells.get(&span).copied()
    }
    pub fn iter(&self) -> impl Iterator<Item = (TacticalSpanId, SurfaceHazard)> + '_ {
        self.cells.iter().map(|(&span, &value)| (span, value))
    }
    /// Apply a surface effect immediately. Water and fire react in either order.
    pub fn apply(
        &mut self,
        span: TacticalSpanId,
        value: SurfaceHazard,
        rules: &HazardPropagationRules,
    ) -> HazardStepDelta {
        use SurfaceHazardKind::*;
        let mut delta = HazardStepDelta::default();
        let next = match self.get(span) {
            Some(existing)
                if value.intensity > 0
                    && value.remaining_turns > 0
                    && matches!((existing.kind, value.kind), (Fire, Water) | (Water, Fire)) =>
            {
                SurfaceHazard {
                    kind: Smoke,
                    intensity: existing.intensity.max(value.intensity),
                    remaining_turns: rules.smoke_turns,
                }
            }
            _ => value,
        };
        self.commit(span, Some(next), &mut delta);
        delta
    }
    pub fn clear(&mut self, span: TacticalSpanId) -> HazardStepDelta {
        let mut delta = HazardStepDelta::default();
        self.commit(span, None, &mut delta);
        delta
    }
    fn commit(
        &mut self,
        span: TacticalSpanId,
        next: Option<SurfaceHazard>,
        delta: &mut HazardStepDelta,
    ) {
        use SurfaceHazardKind::*;
        let before = self.get(span);
        let after = next.filter(|v| v.remaining_turns > 0 && v.intensity > 0);
        if before == after {
            return;
        }
        delta.changes.push(HazardChange {
            span,
            before,
            after,
        });
        if let Some(value) = after {
            self.cells.insert(span, value);
            if before.is_none_or(|v| v.kind != value.kind) {
                match value.kind {
                    Fire | Smoke => delta
                        .intents
                        .push(HazardIntent::Particles(span, value.kind)),
                    Scorched => delta.intents.push(HazardIntent::ScorchDecal(span)),
                    _ => {}
                }
            }
        } else {
            self.cells.remove(&span);
        }
    }

    /// Simultaneous update. Read only the previous turn, resolve water before
    /// ignition and combine competing ignitions by maximum intensity.
    pub fn step_propagation(
        &mut self,
        graph: &TacticalGridGraph,
        wind_xz: Vec2,
        rules: &HazardPropagationRules,
    ) -> HazardStepDelta {
        use SurfaceHazardKind::*;
        let mut pending = BTreeMap::new();
        let mut ignite = BTreeMap::<TacticalSpanId, u8>::new();
        let adjacent = |span: TacticalSpanId| {
            graph
                .neighbors(span)
                .iter()
                .filter(move |edge| {
                    !matches!(edge.move_kind, TacticalMoveKind::JumpGap { .. })
                        && span.floor_substeps.abs_diff(edge.target.floor_substeps)
                            <= u64::from(rules.max_height_difference)
                })
                .map(|edge| edge.target)
        };
        // A drop may have no reverse step. Resolve runoff before any fire
        // spreads, even when the flooded span sorts before the water source.
        let mut runoff = BTreeMap::<TacticalSpanId, u8>::new();
        for (span, water) in self.iter().filter(|(_, v)| v.kind == Water) {
            for target in adjacent(span) {
                if target.floor_substeps <= span.floor_substeps
                    && self.get(target).is_some_and(|v| v.kind == Fire)
                {
                    let best = runoff.entry(target).or_default();
                    *best = (*best).max(water.intensity);
                }
            }
        }
        for (span, value) in self.iter() {
            if !graph.has_clearance(span, 0) {
                pending.insert(span, None);
                continue;
            }
            let mut next = SurfaceHazard {
                remaining_turns: value.remaining_turns.saturating_sub(1),
                ..value
            };
            if value.kind == Fire {
                let water = adjacent(span)
                    .filter_map(|id| self.get(id))
                    .filter(|v| v.kind == Water)
                    .map(|v| v.intensity)
                    .chain(runoff.get(&span).copied())
                    .max();
                if let Some(strength) = water {
                    next.kind = Smoke;
                    next.intensity = strength.max(value.intensity);
                    next.remaining_turns = rules.smoke_turns;
                } else {
                    for target in adjacent(span) {
                        let strength = match self.get(target) {
                            Some(fuel) if fuel.kind == Oil => value.intensity.max(fuel.intensity),
                            None if wind_xz.is_finite() => {
                                let a = i64::from(target.column.a) - i64::from(span.column.a);
                                let b = i64::from(target.column.b) - i64::from(span.column.b);
                                let [dx, dz] = graph.horizontal(a, b);
                                let projection = (dx * f64::from(wind_xz.x)
                                    + dz * f64::from(wind_xz.y))
                                    / (dx * dx + dz * dz).sqrt();
                                if !(projection > 0.
                                    && projection >= f64::from(rules.wind_threshold))
                                {
                                    continue;
                                }
                                value.intensity.saturating_sub(rules.wind_intensity_loss)
                            }
                            _ => continue,
                        };
                        if strength > 0 && rules.fire_turns > 0 {
                            let best = ignite.entry(target).or_default();
                            *best = (*best).max(strength);
                        }
                    }
                    if next.remaining_turns == 0 {
                        next.kind = Scorched;
                        next.remaining_turns = rules.scorched_turns;
                    }
                }
            }
            pending.insert(span, Some(next));
        }
        for (span, intensity) in ignite {
            pending.insert(
                span,
                Some(SurfaceHazard {
                    kind: Fire,
                    intensity,
                    remaining_turns: rules.fire_turns,
                }),
            );
        }
        let mut delta = HazardStepDelta::default();
        for (span, next) in pending {
            self.commit(span, next, &mut delta);
        }
        delta
    }
}
