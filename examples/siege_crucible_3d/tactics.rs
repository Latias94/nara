//! Navigation planning feeds solved velocities to Baryx and the tactical camera.
use super::{ATTACKERS, DemoResult, State, UNITS, start};
use nara::ai::{
    krisix::brain::IndexRange, krisix::prelude::*, krisix_crowd::prelude::CrowdUnitId,
    krisix_spatial::prelude::FlowNext, *,
};
use nara::nav::*;
use nara::prelude::{App, FixedTime, Vec2, Vec3, World};
use std::sync::Arc;
const HOLD_FORMATION: ActionId = ActionId(0);
const ASSAULT_BREACH: ActionId = ActionId(1);
const INTERCEPT_BREACH: ActionId = ActionId(2);
const GATE_INTACT: InputKey = InputKey(0);
const UNIT_READINESS: InputKey = InputKey(1);
const IS_ATTACKER: InputKey = InputKey(2);
const FLOW_PROGRESS: InputKey = InputKey(3);
const THREAT_PROXIMITY: InputKey = InputKey(4);

fn brain() -> Arc<CompiledBrain<'static>> {
    use nara::ai::krisix::brain::{IndexRange, OwnedBrainSpec, ScopeDef};
    let action = |id, start, len| ActionDef {
        id,
        channel: ChannelId(0),
        priority: 1,
        resources: ResourceMask::NONE,
        targeted: true,
        aggregation: Aggregation::CompensatedProduct,
        weight: UtilityValue::ONE,
        hysteresis_multiplier: UtilityValue::try_new(1.08).unwrap(),
        hysteresis_additive: UtilityValue::ZERO,
        considerations: IndexRange::new(start, len),
        min_commit_ticks: TickDelta(3),
        cooldown_ticks: TickDelta(0),
        max_duration_ticks: None,
        quota_bindings: QuotaBindings::NONE,
        cooldown_group: None,
        quota_lease_ticks: TickDelta(0),
        delivery: ActionDeliveryPolicy::Continuous,
    };
    let input = |key, inverse| {
        let (zero, one) = (NormalizedScore::ZERO, NormalizedScore::ONE);
        let (y0, y1) = if inverse { (one, zero) } else { (zero, one) };
        krisix::brain::ConsiderationDef {
            source: InputSource::Agent(key),
            domain_min: zero,
            domain_max: one,
            curve: ResponseCurve::Linear { y0, y1 },
        }
    };
    Arc::new(
        CompiledBrain::bind_owned(OwnedBrainSpec {
            num_channels: 1,
            root_scope: ScopeId(0),
            default_cadence_period: 1,
            scopes: Box::new([ScopeDef {
                id: ScopeId(0),
                parent: None,
                depth: 0,
                actions: IndexRange::new(0, 3),
                transitions: IndexRange::new(0, 0),
                unhandled_completion: UnhandledCompletionPolicy::Stay,
                failure_target: None,
            }]),
            scope_actions: Box::new([HOLD_FORMATION, ASSAULT_BREACH, INTERCEPT_BREACH]),
            actions: Box::new([
                action(HOLD_FORMATION, 0, 2),
                action(ASSAULT_BREACH, 2, 3),
                action(INTERCEPT_BREACH, 5, 3),
            ]),
            considerations: Box::new([
                input(GATE_INTACT, false),
                input(UNIT_READINESS, false),
                input(GATE_INTACT, true),
                input(IS_ATTACKER, false),
                input(FLOW_PROGRESS, false),
                input(GATE_INTACT, true),
                input(IS_ATTACKER, true),
                input(THREAT_PROXIMITY, false),
            ]),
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
        let ai = w.resource::<AiRuntime>();
        let field = ai.spatial().unwrap();
        let cell = cell(field, pos);
        if let Some(c) = cell {
            view.cells.insert(id, c);
        }
        let flow = arrow(field, pos).unwrap_or_default();
        // Keep a positive assault score while the newly opened flow is publishing.
        let progress = cell
            .and_then(|c| field.sample_flow(c))
            .map_or(0., |sample| 12. / (12. + sample.cost as f32));
        let threat = Vec2::new(pos.x, pos.z).length();
        let readiness = if state.frozen {
            0.4
        } else {
            0.95 - 0.025 * (i / 6) as f32
        };
        for (key, value) in [
            (GATE_INTACT, f32::from(!open)),
            (UNIT_READINESS, readiness),
            (IS_ATTACKER, f32::from(attack)),
            (FLOW_PROGRESS, 0.35 + 0.6 * progress),
            (THREAT_PROXIMITY, 8. / (8. + threat)),
        ] {
            view.inputs
                .insert((id, TargetKey::None, key), NormalizedScore::try_new(value)?);
        }
        for (action, target) in [
            (HOLD_FORMATION, if attack { 1 } else { 3 }),
            (ASSAULT_BREACH, 2),
            (INTERCEPT_BREACH, 4),
        ] {
            view.set_candidates(id, action, [TargetKey::Entity(target)]);
        }
        let order = ai
            .kernel()
            .committed_slots()
            .iter()
            .find(|s| s.key.agent == id && s.key.channel == ChannelId(0))
            .map_or(HOLD_FORMATION, |slot| slot.action);
        let lane = (i % 6) as f32 - 2.5;
        let row = if attack { i / 6 } else { (i - ATTACKERS) / 6 } as f32;
        let (dest, speed) = match order {
            ASSAULT_BREACH => (
                Vec3::new(
                    lane * if pos.z < 1. { 0.85 } else { 1.65 },
                    0.,
                    9. - row * 1.25,
                ),
                4.2 + flow.y.max(0.) * 1.7,
            ),
            INTERCEPT_BREACH => (Vec3::new(lane * 1.7, 0., 3. + row * 1.4), 3.1),
            HOLD_FORMATION if attack => (Vec3::new(lane * 1.03, 0., -1.65 - row * 1.3), 2.6),
            HOLD_FORMATION => (Vec3::new(lane * 1.55, 0., 6. + row * 1.6), 2.6),
            _ => unreachable!("unknown siege order"),
        };
        let tracked = ai
            .crowd()
            .unwrap()
            .kinematics()
            .get(CrowdUnitId(100 + i as u64))
            .unwrap();
        let error = Vec2::new(pos.x, pos.z) - Vec2::from_array(tracked.position);
        let mut nav = w.get_mut::<NavAgent3d>(entity).unwrap();
        nav.speed = if state.frozen { 0. } else { speed };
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
