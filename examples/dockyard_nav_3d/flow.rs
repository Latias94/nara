//! The bridge projects XZ into floor zero. Consumers only follow a published front.
use nara::{
    ai::{krisix::prelude::*, krisix_spatial::prelude::*, *},
    prelude::{Transform, Vec3, World},
};
use std::sync::Arc;
fn brain() -> Arc<CompiledBrain<'static>> {
    use nara::ai::krisix::brain::{IndexRange, OwnedBrainSpec, ScopeDef};
    Arc::new(
        CompiledBrain::bind_owned(OwnedBrainSpec {
            num_channels: 1,
            root_scope: ScopeId(0),
            default_cadence_period: 1,
            scopes: Box::new([ScopeDef {
                id: ScopeId(0),
                parent: None,
                depth: 0,
                actions: IndexRange::new(0, 1),
                transitions: IndexRange::new(0, 0),
                unhandled_completion: UnhandledCompletionPolicy::Stay,
                failure_target: None,
            }]),
            scope_actions: Box::new([ActionId(0)]),
            actions: Box::new([ActionDef {
                id: ActionId(0),
                channel: ChannelId(0),
                priority: 1,
                resources: ResourceMask::NONE,
                targeted: true,
                aggregation: Aggregation::Product,
                weight: UtilityValue::ONE,
                hysteresis_multiplier: UtilityValue::ONE,
                hysteresis_additive: UtilityValue::ZERO,
                considerations: IndexRange::new(0, 0),
                min_commit_ticks: TickDelta(0),
                cooldown_ticks: TickDelta(0),
                max_duration_ticks: Some(TickDelta(10)),
                quota_bindings: QuotaBindings::NONE,
                cooldown_group: None,
                quota_lease_ticks: TickDelta(0),
                delivery: ActionDeliveryPolicy::DeferredUntilSettlement,
            }]),
            considerations: Box::new([]),
            lut_table: Box::new([]),
            transitions: Box::new([]),
            slot_writes: Box::new([]),
            transient_slots: Box::new([]),
            persistent_slots: Box::new([]),
            group_slots: Box::new([]),
            num_cooldown_groups: 0,
            quota_pools: Box::new([]),
        })
        .unwrap(),
    )
}
fn field() -> SpatialAiWorld {
    // Both writable and published pages can remain pinned by a replay slot.
    let pages = 32;
    let grid = ChunkedGridField::new_owned(GridConfig {
        layer_params: [None; MAX_LAYERS],
        chunk_size: 16,
        chunks_x: 2,
        chunks_y: 1,
        floors: 1,
        layers: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        update_policy: UpdatePolicy::EveryTick,
        diffusion: 1.,
        decay: 0.,
        layout_skew: FieldLayoutSkew(0),
        max_portals: 2,
        tile_pool_pages: pages,
    })
    .unwrap();
    let mut flow = FlowField::new_owned(FlowConfig {
        chunk_size: 16,
        chunks_x: 2,
        chunks_y: 1,
        floors: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        max_goals: 2,
        max_portals: 2,
        layout_skew: FieldLayoutSkew(0),
        tile_pool_pages: pages,
    })
    .unwrap();
    flow.set_goal(flow.local_to_cell(0, 6, 19).unwrap())
        .unwrap();
    let graph = TacticalGraphField::new_owned(
        GraphConfig {
            layer_params: [None; MAX_LAYERS],
            layers: 1,
            update_policy: UpdatePolicy::EveryTick,
            diffusion: 1.,
            decay: 0.5,
        },
        &[TargetKey::Entity(1), TargetKey::Entity(2)],
        &[0, 1, 1],
        &[1],
        &[NormalizedScore::ONE],
    )
    .unwrap();
    SpatialAiWorld::new(grid, flow, graph, EqsPool::new_owned(4, 4).unwrap())
}

pub fn runtime() -> Result<AiRuntime, AiError> {
    let brain = brain();
    let config = KernelConfig::for_brain(&brain, 16, 8);
    let mut ai = AiRuntime::new(brain, config, 2, 6)?;
    ai.attach_spatial(field())?;
    AiRuntime::capture(&mut ai)?;
    Ok(ai)
}

pub fn spatial(world: &World) -> &SpatialAiWorld {
    world.resource::<AiRuntime>().spatial().unwrap()
}

pub fn direction(world: &World, p: Vec3) -> Option<Vec3> {
    let field = spatial(world);
    let cell = field
        .flow
        .local_to_cell(0, p.z.floor() as usize, p.x.floor() as usize)?;
    let FlowNext::Step(dir) = field.sample_flow(cell)?.next else {
        return None;
    };
    let (dx, dz) = dir.delta();
    Some(Vec3::new(dx as f32, 0., dz as f32))
}

#[derive(Clone, Copy)]
pub struct Crew {
    pub pose: Transform,
    pub target: Vec3,
    pub revision: u64,
    pub home: Vec3,
}
impl Crew {
    pub fn new(i: usize) -> Self {
        let home = Vec3::new(
            1.5 + 2. * (i / 2) as f32,
            0.,
            if i.is_multiple_of(2) { 4.5 } else { 11.5 },
        );
        Self {
            pose: Transform::from_translation(home),
            target: home,
            revision: 0,
            home,
        }
    }
    pub fn advance(&mut self, world: &World) {
        let p = self.pose.translation;
        let field = spatial(world);
        let revision = field.flow.topology_revision().0;
        if p == self.target || revision != self.revision {
            // A publication can arrive mid-stride. Discard the old target immediately
            // and wait for the matching search front before leaving this cell.
            let mut center = p.floor() + Vec3::new(0.5, 0., 0.5);
            let cell = |at: Vec3| {
                field
                    .flow
                    .local_to_cell(0, at.z as usize, at.x as usize)
                    .unwrap()
            };
            if !field.flow.is_open(cell(center)) {
                // A falling crate can cover an occupied cell. Move to the nearest
                // open berth in a stable row-major tie order before resuming.
                let cfg = field.flow.config();
                center = (0..cfg.height())
                    .flat_map(|z| {
                        (0..cfg.width()).map(move |x| Vec3::new(x as f32 + 0.5, 0., z as f32 + 0.5))
                    })
                    .filter(|&q| field.flow.is_open(cell(q)))
                    .min_by(|a, b| a.distance_squared(p).total_cmp(&b.distance_squared(p)))
                    .expect("permanent quay cells");
                self.target = center;
            } else if field
                .flow
                .goals()
                .iter()
                .any(|goal| goal.cell == cell(center))
            {
                // Completed deliveries rejoin the next shift at the western staging area.
                self.pose.translation = self.home;
                self.target = self.home;
                return;
            } else {
                let Some(dir) = direction(world, center) else {
                    return;
                };
                self.target = center + dir;
            }
            self.revision = revision;
            self.pose.look_at(self.target, Vec3::Y);
        }
        self.pose.translation = p.move_towards(self.target, 2.5 * crate::STEP.as_secs_f32());
    }
}
