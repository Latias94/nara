//! Navigation planning feeds solved velocities to Baryx and the tactical camera.
use super::{ATTACKERS, DemoResult, State, UNITS, start};
use nara::ai::{
    krisix::brain::IndexRange, krisix::prelude::*, krisix_crowd::prelude::CrowdUnitId,
    krisix_spatial::prelude::FlowNext, *,
};
use nara::nav::*;
use nara::prelude::{App, FixedTime, Vec2, Vec3, World};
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
                max_duration_ticks: Some(TickDelta(1)),
                quota_pool: None,
                quota_lease_ticks: TickDelta(0),
                delivery: ActionDeliveryPolicy::Continuous,
            }]),
            considerations: Box::new([]),
            lut_table: Box::new([]),
            transitions: Box::new([]),
            slot_writes: Box::new([]),
            transient_slots: Box::new([]),
            persistent_slots: Box::new([]),
            quota_pools: Box::new([]),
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
    // The only goal is in the keep. While disconnected, the vanguard
    // follows its formation slots. The carve publication unlocks the field.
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
    flow.set_goal(flow.local_to_cell(0, 25, 16).unwrap())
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
        FixedTime::DEFAULT_TIMESTEP.as_secs_f32(),
    )
    .unwrap();
    c.spawn_units(
        (0..count)
            .rev()
            .map(|i| {
                (
                    CrowdUnitId(100 + i as u64),
                    CrowdGroup::Regiment(AgentId(if i < ATTACKERS {
                        1
                    } else {
                        ATTACKERS as u64 + 1
                    })),
                    CrowdArchetypeId(0),
                    CrowdMotion {
                        position: [start(i).x, start(i).z],
                        velocity: [0.; 2],
                    },
                )
            })
            .collect(),
    )
    .unwrap();
    c
}

pub fn mesh() -> (Vec<Vec3>, Vec<[u32; 3]>) {
    // Plan in body-center space. Hodox first steers toward the surface,
    // so using the deck's visual Y here would command only vertical motion.
    let mut vertices = vec![];
    let mut faces = vec![];
    // Shared vertices keep the narrow portal welded to both wider decks.
    for z in -14..=12 {
        for x in -10..=10 {
            let i = vertices.len() as u32;
            vertices.push(Vec3::new(x as f32, 0.32, z as f32));
            let width = if z < -1 {
                4
            } else if z < 1 {
                3
            } else {
                10
            };
            if z < 12 && (-width..width).contains(&x) {
                faces.extend([[i, i + 1, i + 22], [i, i + 22, i + 21]]);
            }
        }
    }
    (vertices, faces)
}
pub fn install(app: &mut App) -> DemoResult {
    let (v, f) = mesh();
    let nav = NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::new(v, f)?))?;
    let b = brain();
    let config = KernelConfig::for_brain(&b, 64, 8);
    let capacity = AiRuntime::recommended_snapshot_pool_capacity(33, 32, 4);
    let mut runtime = AiRuntime::new(b, config, 2, capacity)?;
    let agents: Vec<_> = (0..UNITS)
        .map(|i| AiAgent::new(AgentId(i as u64 + 1), PhaseSlot(0)))
        .collect();
    runtime.sync_agents(agents.iter().copied())?;
    runtime.attach_spatial(field(2, capacity))?;
    runtime.attach_crowd(crowd(UNITS, 2))?;
    runtime.capture()?;
    app.insert_resource(nav)?
        .insert_resource(runtime)?
        .insert_resource(NavFlowGridMapping {
            origin: [-16., 0.32, -16.],
            ..Default::default()
        })?;
    let w = app.world_mut()?;
    for (i, agent) in agents.into_iter().enumerate() {
        let e = w.resource::<super::sim::Bodies>().0[i];
        let mut nav = NavAgent3d::default().with_speed(4.).with_acceleration(22.);
        nav.radius = 0.32;
        nav.height = 1.25;
        nav.time_horizon = 0.62;
        nav.max_snap_distance = 1.;
        w.entity_mut(e).insert((agent, nav));
    }
    Ok(())
}
fn cell(field: &SpatialAiWorld, pos: Vec3) -> Option<krisix::prelude::CellKey> {
    field.flow.local_to_cell(
        0,
        (pos.z + 16.).floor() as usize,
        (pos.x + 16.).floor() as usize,
    )
}
pub fn arrow(field: &SpatialAiWorld, pos: Vec3) -> Option<Vec2> {
    let FlowNext::Step(dir) = field.sample_flow(cell(field, pos)?)?.next else {
        return None;
    };
    let (x, z) = dir.delta();
    Some(Vec2::new(x as f32, z as f32).normalize())
}
pub fn orders(w: &mut World, state: &State) -> super::SystemResult {
    let open = state.breach > 0;
    let ids = w.resource::<super::sim::Bodies>().0.clone();
    let mut view = AiReadView::default();
    let mut motion = Vec::with_capacity(UNITS);
    for (i, &entity) in ids.iter().take(UNITS).enumerate() {
        let id = AgentId(i as u64 + 1);
        let attack = i < ATTACKERS;
        let pos = state.poses[i].translation;
        let target = TargetKey::Entity(match (attack, open) {
            (true, false) => 1,
            (true, true) => 2,
            (false, false) => 3,
            (false, true) => 4,
        });
        view.set_candidates(id, ActionId(0), [target]);
        let ai = w.resource::<AiRuntime>();
        let field = ai.spatial().unwrap();
        if let Some(c) = cell(field, pos) {
            view.cells.insert(id, c);
        }
        let order = ai
            .kernel()
            .committed_slots()
            .iter()
            .find(|s| s.key.agent == id)
            .map(|s| s.target);
        let moving = order == Some(TargetKey::Entity(2)) || order == Some(TargetKey::Entity(4));
        let lane = (i % 6) as f32 - 2.5;
        let row = if attack { i / 6 } else { (i - ATTACKERS) / 6 } as f32;
        let dest = match (attack, moving) {
            (true, false) => Vec3::new(lane * 1.03, 0., -1.65 - row * 1.3),
            (true, true) => Vec3::new(
                lane * if pos.z < 1. { 0.85 } else { 1.65 },
                0.,
                9. - row * 1.25,
            ),
            (false, false) => Vec3::new(lane * 1.55, 0., 6. + row * 1.6),
            (false, true) => Vec3::new(lane * 1.7, 0., 3. + row * 1.4),
        };
        let flow = arrow(field, pos).unwrap_or_default();
        let tracked = ai
            .crowd()
            .unwrap()
            .kinematics()
            .get(CrowdUnitId(100 + i as u64))
            .unwrap();
        let error = Vec2::new(pos.x, pos.z) - Vec2::from_array(tracked.position);
        let mut nav = w.get_mut::<NavAgent3d>(entity).unwrap();
        nav.speed = if state.frozen {
            0.
        } else if attack && moving {
            4.2 + flow.y.max(0.) * 1.7
        } else {
            2.6
        };
        nav.set_destination(dest.with_y(0.32));
        let v = nav.velocity();
        motion.push((
            CrowdUnitId(100 + i as u64),
            (Vec2::new(v.x, v.z) + error * 12.).to_array(),
        ));
    }
    let mut rt = w.resource_mut::<AiRuntime>();
    let mut crowd = rt.crowd_mut().unwrap();
    for (unit, v) in motion {
        crowd.set_velocity(unit, v)?;
    }
    w.insert_resource(view);
    Ok(())
}
