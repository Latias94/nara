use nara::ai::{krisix::brain::IndexRange, krisix::prelude::*, krisix_htn::prelude::*, *};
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
fn domain(action: u16, target: TargetKey) -> Arc<CompiledDomain<'static>> {
    let task = TaskDef::Primitive {
        action: ActionId(action),
        default_target: target,
        target_fact: None,
        precond_start: 0,
        precond_len: 0,
        exec_cond_start: 0,
        exec_cond_len: 0,
        effect_start: 0,
        effect_len: 0,
    };
    Arc::new(
        CompiledDomain::bind_owned(DomainSpec {
            facts: &[FactDef {
                kind: FactKind::Bool,
                default: FactValue::Bool(false),
            }],
            tasks: &[task],
            methods: &[],
            subtasks: &[],
            conditions: &[],
            effects: &[],
        })
        .unwrap(),
    )
}
fn field(side: u16, capacity: usize) -> SpatialAiWorld {
    use krisix_spatial::prelude::*;

    // Both writable and published pages can remain pinned by a replay slot.
    let tiles = usize::from(side).pow(2);
    let grid = ChunkedGridField::new_owned(GridConfig {
        layer_params: [None; MAX_LAYERS],
        chunk_size: 16,
        chunks_x: side,
        chunks_y: side,
        floors: 1,
        layers: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        update_policy: UpdatePolicy::EveryTick,
        diffusion: 1.,
        decay: 0.,
        layout_skew: FieldLayoutSkew(0),
        max_portals: 2,
        tile_pool_pages: tiles * capacity * 2,
    })
    .unwrap();
    let mut flow = FlowField::new_owned(FlowConfig {
        chunk_size: 16,
        chunks_x: side,
        chunks_y: side,
        floors: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        max_goals: 2,
        max_portals: 2,
        layout_skew: FieldLayoutSkew(0),
        tile_pool_pages: tiles * capacity * 2,
    })
    .unwrap();
    flow.set_goal(flow.local_to_cell(0, 0, 8).unwrap()).unwrap();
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
fn crowd(count: usize, workers: usize) -> CrowdAiWorld {
    use krisix_crowd::prelude::*;
    let cfg = CompiledCrowdConfig::bind_owned(OwnedCrowdConfigSpec {
        archetypes: vec![CrowdArchetypeDef {
            id: CrowdArchetypeId(0),
            actions: IndexRange::new(0, 1),
        }],
        archetype_actions: vec![CrowdActionId(0)],
        actions: vec![CrowdActionDef {
            id: CrowdActionId(0),
            priority: 1,
            aggregation: Aggregation::Product,
            weight: UtilityValue::ONE,
            hysteresis_multiplier: UtilityValue::ONE,
            hysteresis_additive: UtilityValue::ZERO,
            considerations: IndexRange::new(0, 0),
            min_commit_ticks: TickDelta(0),
            cooldown_ticks: TickDelta(0),
        }],
        ..Default::default()
    })
    .unwrap();
    let mut c = CrowdAiWorld::new(
        Arc::new(cfg),
        CrowdWorldConfig::new(count, 8, 8),
        workers,
        super::fixture::DT.as_secs_f32(),
    )
    .unwrap();
    c.spawn_units(
        (0..count)
            .rev()
            .map(|i| {
                (
                    CrowdUnitId(100 + i as u64),
                    CrowdGroup::Regiment(AgentId(1)),
                    CrowdArchetypeId(0),
                    CrowdMotion {
                        position: [i as f32, 0.],
                        velocity: [1., -1.],
                    },
                )
            })
            .collect(),
    )
    .unwrap();
    c
}
pub fn runtime(agents: &[AiAgent], origin: u64) -> AiRuntime {
    let cfg = super::duel::config(0);
    let capacity = AiRuntime::recommended_snapshot_pool_capacity(
        cfg.snapshot_capacity,
        usize::from(cfg.max_prediction),
        4,
    );
    let b = brain();
    let settings = KernelConfig::for_brain(&b, 16, 8);
    let mut rt = AiRuntime::new(b, settings, 2, capacity).unwrap();
    rt.sync_agents(agents.iter().copied()).unwrap();
    rt.configure_htn(
        domain(0, TargetKey::Entity(1)),
        PlannerLimits {
            max_depth: 4,
            max_frames: 8,
            max_facts: 1,
            max_expansions: 16,
            max_plan_steps: 4,
            max_undo_entries: 4,
        },
    )
    .unwrap();
    rt.planner_mut(AgentId(1))
        .unwrap()
        .begin_plan(TaskId(0), Tick(origin), TickDelta(12), ReplanMode::Replace)
        .unwrap();
    rt.attach_spatial(field(1, capacity)).unwrap();
    rt.attach_crowd(crowd(8, 2)).unwrap();
    rt.capture().unwrap();
    rt
}
