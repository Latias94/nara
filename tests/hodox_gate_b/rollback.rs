use super::*;
use nara_ai::{
    krisix::prelude::*,
    krisix_spatial::prelude::{FlowNext, FlowSample},
    *,
};
use nara_app::{CoreStage, FixedCheckpoint, FixedResourceCheckpoint, FixedSimSet};
use nara_ecs::{IntoScheduleConfigs, World};
use nara_input::{
    ActionContext, ActionValue, FixedActionState, InputPlugin, InputSeatId, RecordedActions,
};
use nara_net::{
    NetError,
    input::QuantizedInputFrame,
    participant::{AuthorityDomain, PortableParticipant},
    portable::{NARA_PORTABLE_V1, PortableEnvelope, PortableEnvelopeLimits, PortableState},
    reelback::wire::SchemaFingerprint,
    reelback_core::{
        BeforeFrame, CheckpointAnchor, EntityKey, PortableCheckpoint, RollbackBackend,
    },
    rollback::{
        NaraSimulation, PortableSetup, RollbackIdentity, RollbackLocal, RollbackWorldRunner,
    },
    schema::{HostManifest, NetMode},
};
use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsWorld3d, RigidBody3d, Velocity3d};
type Sim = NaraSimulation<QuantizedInputFrame>;

struct AiPortableParticipant;

impl PortableParticipant for AiPortableParticipant {
    fn section_id(&self) -> &'static str {
        AiAgent::KEY
    }
    fn covered_checkpoint_keys(&self) -> &'static [&'static str] {
        &[AiRuntime::KEY]
    }
    fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
        let runtime = world
            .get_resource::<AiRuntime>()
            .ok_or_else(|| NetError::PortableCheckpoint("missing AiRuntime".into()))?;
        AiSnapshot::capture(runtime)
            .and_then(|s| s.bytes())
            .map_err(|e| NetError::PortableCheckpoint(e.to_string()))
    }
    fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError> {
        AiSnapshot::from_bytes(bytes)
            .and_then(|s| s.restore_world(world))
            .map_err(|e| NetError::PortableCheckpoint(e.to_string()))
    }
}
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
fn ground(x: i32, y: f32) -> (NavTileCoord, NavMeshTile3d) {
    let mut vertices = vec![];
    let mut faces = vec![];
    for row in 0..=8 {
        for col in 0..=8 {
            vertices.push(Vec3::new((x * 8 + col) as f32, y, row as f32));
            if row < 8 && col < 8 {
                let i = (row * 9 + col) as u32;
                faces.extend([[i, i + 1, i + 10], [i, i + 10, i + 9]]);
            }
        }
    }
    (
        NavTileCoord::new(x, 0),
        NavMeshTile3d::new(NavMesh3dAsset::new(vertices, faces).unwrap()),
    )
}
fn passage(z: f32, x: f32) -> OffMeshLink3d {
    OffMeshLink3d {
        start: Vec3::new(1.5, 0., z),
        end: Vec3::new(x, 0., z),
        bidirectional: false,
        cost_multiplier: 0.01,
        area: NavAreaId(0),
        tag: if z == 0.5 { 2 } else { 1 },
    }
}
fn identity(i: u64) -> RollbackIdentity {
    RollbackIdentity(EntityKey::try_from_raw(i, 1).unwrap())
}
fn runner(candidate: bool, mismatch: bool) -> Result<RollbackWorldRunner, NetError> {
    let mut app = App::new();
    app.add_plugins((
        InputPlugin,
        SpatialPlugin,
        Physics3dPlugin::baryx(),
        Nav2dPlugin,
        Nav3dPlugin,
        TiledNavMesh3dPlugin::default().with_deterministic_bakes(true),
        AiPlugin,
        NavSpatialBridge3dPlugin,
    ))
    .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    let brain = brain();
    let config = KernelConfig::for_brain(&brain, 16, 8);
    let mut ai = AiRuntime::new(brain, config, 2, 16).unwrap();
    ai.attach_spatial(field(1, 16)).unwrap();
    AiRuntime::capture(&mut ai).unwrap();
    app.insert_resource(ai).unwrap();
    let mut grid = TiledNavMesh3d::new(grid_config()).unwrap();
    grid.prepare_batch(
        [ground(0, 0.), ground(1, if mismatch { 0.25 } else { 0. })],
        hodox::TileOwner {
            region: 1,
            instance: 1,
            generation: 1,
        },
    )
    .unwrap();
    grid.decide_batch(true).unwrap();
    let ride = passage(6.5, 14.5);
    let mut agent = NavAgent3d::default()
        .with_speed(1.)
        .with_motion_mode(MotionMode::Transform);
    if !mismatch {
        grid.add_off_mesh_link(ride, 0.).unwrap();
        agent.follow_path(grid.find_path(ride.start, ride.end, 0.).unwrap());
    }
    let w = app.world_mut()?;
    if candidate {
        w.spawn(RollbackLocal);
    }
    let id = identity(1);
    w.spawn((
        id,
        id.spatial_identity(),
        Transform::from_translation(ride.start),
        agent,
        AiAgent::new(AgentId(1), PhaseSlot(0)),
    ));
    let id = identity(2);
    let barrier = w
        .spawn((
            id,
            id.spatial_identity(),
            NavObstacle3d {
                carve: true,
                enabled: false,
                ..NavObstacle3d::cylinder(0.125, 1.)
            },
            Transform::from_xyz(7., 0.5, 4.),
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Velocity3d::default(),
        ))
        .id();
    let mut physics = PhysicsWorld3d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    physics.set_gravity(Vec3::ZERO).unwrap();
    physics.register_networked_entity(barrier, id.0, 1).unwrap();
    w.insert_resource(physics);
    w.insert_resource(grid);
    w.insert_resource(NavMesh3dQuery::new(Arc::new(square(0., 0., 4.))).unwrap());
    let floor = NavMesh2dAsset::new(
        vec![Vec2::ZERO, Vec2::X * 16., Vec2::Y * 16.],
        vec![[0, 1, 2]],
    )
    .unwrap();
    w.insert_resource(NavMesh2dQuery::new(Arc::new(floor)).unwrap());
    let id = identity(3);
    w.spawn((
        id,
        id.spatial_identity(),
        Transform::from_xyz(1., 1., 0.),
        NavAgent2d::autonomous(Vec2::new(12., 1.)).with_speed(1.),
    ));
    let id = identity(4);
    w.spawn((
        id,
        id.spatial_identity(),
        Transform::from_xyz(1., 10., 0.),
        NavObstacle2d::circle(0.5),
    ));
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |w: &mut World| {
            let actions = w
                .resource::<FixedActionState>()
                .for_seat(InputSeatId::new(0));
            let enabled = actions.pressed("block");
            let tiny = actions.pressed("defer");
            let carve = actions.pressed("carve");
            if enabled {
                assert!((w.get::<Transform>(barrier).unwrap().translation.x - 8.).abs() < 0.001);
            }
            w.get_mut::<NavObstacle3d>(barrier).unwrap().enabled = enabled;
            w.resource_mut::<TiledNavMesh3d>().set_carve_budget(
                usize::from(carve),
                if tiny {
                    hodox::CarveBudget {
                        max_output_faces: 1,
                        ..Default::default()
                    }
                } else {
                    Default::default()
                },
            );
        })
        .in_set(FixedSimSet::NavPlan)
        .before(Nav3dUpdateSet),
    )
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|w: &mut World| {
            if w.resource::<FixedActionState>()
                .for_seat(InputSeatId::new(0))
                .pressed("open")
            {
                w.resource_mut::<TiledNavMesh3d>()
                    .add_off_mesh_link(passage(0.5, 8.5), 0.)
                    .unwrap();
            }
        })
        .in_set(FixedSimSet::NavPlan)
        .after(Nav3dUpdateSet),
    )
    .unwrap();
    // Baryx writes back the F39 movement. Navigation reads that position at F40.
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |w: &mut World| {
            let move_body = w
                .resource::<FixedActionState>()
                .for_seat(InputSeatId::new(0))
                .pressed("move");
            w.get_mut::<Velocity3d>(barrier).unwrap().linear.x = if move_body { 10. } else { 0. };
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let mut r = RollbackWorldRunner::new(app)?;
    r.register_portable(AiPortableParticipant)?;
    assert!(
        r.coverage_audit().is_portable_ready(),
        "{:?}",
        r.coverage_audit()
    );
    Ok(r)
}
fn simulation(mismatch: bool, limits: PortableEnvelopeLimits) -> Sim {
    simulation_with_island(mismatch, limits, false)
}
fn simulation_with_island(mismatch: bool, limits: PortableEnvelopeLimits, attached: bool) -> Sim {
    let mut s = Sim::new(runner(false, false).unwrap()).unwrap();
    s.enable_portable(PortableSetup {
        manifest: HostManifest {
            mode: NetMode::Arena,
            fixed_dt_nanos: DT.as_nanos() as u64,
            seed: 11,
            input_layout_version: 1,
            max_seats: 2,
            schema_fingerprint: SchemaFingerprint([0; 32]),
            content_digest: [1; 32],
            ai_nav_digest: [2; 32],
            dictionary_digest: [3; 32],
            quantization_version: 1,
            physics_backend_tag: 1,
            physics_ppm_2d: 0.,
            capacity_3d: Default::default(),
        },
        state: PortableState {
            match_id: 7,
            domain: AuthorityDomain::ArenaCommitted,
            delivered_through: 0,
            anchor: CheckpointAnchor {
                basis: Default::default(),
                running_prefix: [0; 32],
            },
            rng: [1; 4],
            identities: vec![],
        },
        limits,
        factory: Box::new(move |_| {
            let mut r = runner(true, mismatch)?;
            r.step(DT, Default::default())?;
            if attached {
                let world = r.app_mut().world_mut()?;
                let e = world
                    .iter_entities()
                    .find(|e| e.contains::<NavObstacle2d>())
                    .unwrap()
                    .id();
                world.entity_mut(e).insert(NavObstacleIsland::default());
            }
            Ok(r)
        }),
    })
    .unwrap();
    s
}
fn step(s: &mut Sim, f: u64) {
    let actions = RecordedActions::from_parts(
        [
            ("move", f == 39),
            ("block", f >= 40),
            ("defer", f == 41),
            ("carve", f >= 41),
            ("open", f == 43),
        ]
        .into_iter()
        .filter(|a| a.1)
        .map(|(a, _)| {
            (
                InputSeatId::new(0),
                nara_input::ActionId::new(a).unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )
        }),
        [],
        [],
    )
    .unwrap();
    let input = QuantizedInputFrame::from_recorded_actions(&actions, false, vec![]).unwrap();
    s.step_standalone(BeforeFrame(f - 1), &[input]).unwrap();
}
fn grid(s: &Sim) -> &TiledNavMesh3d {
    s.runner().app().world().resource()
}
fn query(s: &mut Sim) -> nara_ecs::Mut<'_, NavMesh3dQuery> {
    s.runner_mut().app_mut().world_mut().unwrap().resource_mut()
}
fn spatial(s: &Sim) -> &SpatialAiWorld {
    s.runner()
        .app()
        .world()
        .resource::<AiRuntime>()
        .spatial()
        .unwrap()
}
#[derive(Debug, PartialEq)]
struct Trace {
    digest: [u8; 32],
    nav: [u8; 32],
    progress: u32,
    route: Vec<[u32; 3]>,
    links: Vec<u32>,
    log: std::collections::VecDeque<NavPublication>,
    cursor: u64,
    samples: Vec<Option<FlowSample>>,
}
fn trace(s: &Sim) -> Trace {
    let g = grid(s);
    let field = spatial(s);
    let w = s.runner().app().world();
    let rider = w
        .iter_entities()
        .find_map(|e| e.get::<NavAgent3d>())
        .unwrap();
    let p = rider.active_off_mesh_link().unwrap().progress;
    assert!(p > 0. && p < 1.);
    let route = g
        .find_path(Vec3::new(1.5, 0., 0.5), Vec3::new(8.5, 0., 0.5), 0.)
        .unwrap();
    Trace {
        digest: s.runner().canonical_digest().unwrap(),
        nav: g.world_digest(),
        progress: p.to_bits(),
        route: route
            .points()
            .iter()
            .map(|v| v.to_array().map(f32::to_bits))
            .collect(),
        links: route.links().iter().map(|l| l.tag).collect(),
        log: g.publications().clone(),
        cursor: field.nav_pub_next_seq(),
        samples: (0..128)
            .map(|i| field.sample_flow(field.flow.local_to_cell(0, i / 16, i % 16).unwrap()))
            .collect(),
    }
}
fn replay(s: &mut Sim) -> [Trace; 2] {
    [43, 44].map(|f| {
        step(s, f);
        trace(s)
    })
}
fn rejected(s: &mut Sim, b: &[u8]) {
    let before = s.runner().canonical_digest().unwrap();
    assert!(s.decode_checkpoint(b).is_err());
    assert_eq!(before, s.runner().canonical_digest().unwrap());
}
pub(super) fn qualify() {
    let mut s = simulation(false, Default::default());
    for f in 1..=40 {
        step(&mut s, f)
    }
    let flow = &spatial(&s).flow;
    for x in [7, 8] {
        assert!(
            !grid(&s)
                .view()
                .masked_faces(TileCoord((x / 8) as i32, 0))
                .is_empty()
        );
        assert_eq!(
            flow.traversal_cost(flow.local_to_cell(0, x - 4, x).unwrap()),
            Some(0)
        );
    }
    step(&mut s, 41);
    let base = grid(&s).portable_checkpoint().unwrap();
    assert_eq!(base.dirty_queue.len(), 2);
    assert!(base.dirty_queue.values().all(|v| v.staged.is_none()));
    step(&mut s, 42);
    let target = grid(&s).portable_checkpoint().unwrap();
    assert_eq!(
        target
            .dirty_queue
            .values()
            .filter(|v| v.staged.is_some())
            .count(),
        1
    );
    let bytes = portable::compute_delta(&base, &target).encode().unwrap();
    assert!(bytes.starts_with(b"HODXDL\x02\0"));
    let delta = portable::SparseDelta::decode_with_budget(&bytes, &mut Default::default()).unwrap();
    let applied = portable::apply_delta(&base, &delta).unwrap();
    assert_eq!(applied.encode().unwrap(), target.encode().unwrap());
    assert!(portable::diff_checkpoints(&applied, &target).is_empty());
    let at42 = trace(&s);
    let mut slot = None;
    s.capture(&mut slot).unwrap();
    let mut checkpoint = vec![];
    assert_eq!(
        s.encode_checkpoint(&mut checkpoint).unwrap(),
        BeforeFrame(42)
    );
    assert_eq!(checkpoint.first_chunk::<8>(), Some(NARA_PORTABLE_V1));
    for magic in [b"HODXCP\x02\0", b"KRISIXCP"] {
        assert!(checkpoint.windows(8).any(|v| v == magic));
    }
    let expected = replay(&mut s);
    assert_eq!(at42.links, [1]);
    assert_eq!(expected[0].links, [2]);
    assert!(expected[1].cursor > at42.cursor);
    let flow = &spatial(&s).flow;
    for x in [7, 8] {
        assert_eq!(
            flow.traversal_cost(flow.local_to_cell(0, x - 4, x).unwrap()),
            Some(1)
        );
        assert!(expected[1].samples[(x - 4) * 16 + x].is_some());
    }
    assert!(
        grid(&s)
            .portable_checkpoint()
            .unwrap()
            .dirty_queue
            .is_empty()
    );
    assert!(
        expected[0]
            .log
            .iter()
            .any(|p| p.0 == 43 && p.2.static_tiles().eq([TileCoord(0, 0), TileCoord(1, 0)]))
    );
    assert!(expected[0].progress > at42.progress && expected[1].progress > expected[0].progress);
    assert_eq!(
        expected[1].samples[1].unwrap().next,
        FlowNext::Portal(spatial(&s).flow.local_to_cell(0, 0, 8).unwrap())
    );
    let edit = query(&mut s).prepare_connectivity(false);
    let token = query(&mut s).stage_connectivity(false).unwrap();
    s.restore(slot.as_ref().unwrap()).unwrap();
    assert!(query(&mut s).publish_connectivity(edit).is_err());
    let fresh = query(&mut s).stage_connectivity(false).unwrap();
    assert!(query(&mut s).cancel_connectivity(&token).is_err());
    query(&mut s).cancel_connectivity(&fresh).unwrap();
    assert_eq!(trace(&s), at42);
    assert_eq!(replay(&mut s), expected);
    s.recycle_slot(&mut slot);
    let mut other = simulation(false, Default::default());
    let mut env = PortableEnvelope::decode(&checkpoint, Default::default()).unwrap();
    let section = &mut env
        .sections
        .iter_mut()
        .find(|(k, _)| k == "navigation-3d")
        .unwrap()
        .1;
    section[32] ^= 1;
    rejected(&mut other, &env.encode(Default::default()).unwrap());
    rejected(&mut other, &checkpoint[..checkpoint.len() - 1]);
    rejected(&mut simulation(true, Default::default()), &checkpoint);
    rejected(
        &mut simulation(
            false,
            PortableEnvelopeLimits {
                total_bytes: checkpoint.len() - 1,
                ..Default::default()
            },
        ),
        &checkpoint,
    );
    let abandoned = query(&mut other).prepare_connectivity(false);
    let abandoned_token = query(&mut other).stage_connectivity(false).unwrap();
    assert_eq!(
        other.decode_checkpoint(&checkpoint).unwrap(),
        BeforeFrame(42)
    );
    assert!(query(&mut other).publish_connectivity(abandoned).is_err());
    let fresh = query(&mut other).stage_connectivity(false).unwrap();
    assert!(
        query(&mut other)
            .cancel_connectivity(&abandoned_token)
            .is_err()
    );
    query(&mut other).cancel_connectivity(&fresh).unwrap();
    assert_eq!(trace(&other), at42);
    let mut reencoded = vec![];
    other.encode_checkpoint(&mut reencoded).unwrap();
    let sections = |bytes: &[u8]| {
        PortableEnvelope::decode(bytes, Default::default())
            .unwrap()
            .sections
            .into_iter()
            .filter(|(id, _)| id.starts_with("navigation-"))
            .collect::<Vec<_>>()
    };
    assert!(sections(&reencoded) == sections(&checkpoint));
    assert_eq!(replay(&mut other), expected);
}

#[test]
fn composite_ai_section_exclusively_owns_both_fixed_descriptors() {
    struct Duplicate(&'static str, &'static [&'static str]);
    impl PortableParticipant for Duplicate {
        fn section_id(&self) -> &'static str {
            self.0
        }
        fn covered_checkpoint_keys(&self) -> &'static [&'static str] {
            self.1
        }
        fn export(&self, _: &World) -> Result<Vec<u8>, NetError> {
            unreachable!()
        }
        fn import(&self, _: &mut World, _: &[u8]) -> Result<(), NetError> {
            unreachable!()
        }
    }
    let mut r = runner(false, false).unwrap();
    assert!(r.coverage_audit().is_portable_ready());
    assert!(r.register_portable(Duplicate(AiRuntime::KEY, &[])).is_err());
    for key in [&[AiAgent::KEY], &[AiRuntime::KEY], &["unknown"]] {
        assert!(r.register_portable(Duplicate("other", key)).is_err());
    }
    r.register_portable(Duplicate("other", &[])).unwrap();
}

#[test]
fn area_publications_reprice_flow_cells_on_the_next_fixed_tick() {
    let mut app = App::new();
    app.add_plugins((Nav3dPlugin, AiPlugin, NavSpatialBridge3dPlugin))
        .unwrap();
    let brain = brain();
    let config = KernelConfig::for_brain(&brain, 16, 8);
    let mut ai = AiRuntime::new(brain, config, 2, 16).unwrap();
    ai.attach_spatial(field(1, 16)).unwrap();
    AiRuntime::capture(&mut ai).unwrap();
    let mut query = NavMesh3dQuery::new(Arc::new(square(0., 0., 16.))).unwrap();
    let area = NavAreaId(4);
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(area, 9.).unwrap();
    query.set_filter(filter);
    app.insert_resource(query)
        .unwrap()
        .insert_resource(ai)
        .unwrap();
    for (step, expected) in [1, 9, 1].into_iter().enumerate() {
        if step > 0 {
            let mut query = app.world_mut().unwrap().resource_mut::<NavMesh3dQuery>();
            if step == 1 {
                let point = Vec3::new(4.5, 0., 1.5);
                assert_eq!(query.set_area_in_bounds(point, point, area), Ok(1));
            } else {
                assert_eq!(query.clear_area_overrides(), Ok(1));
            }
        }
        let cursor = app
            .world()
            .resource::<NavMesh3dQuery>()
            .publications()
            .back()
            .unwrap()
            .1
            + 1;
        app.step_fixed(DT).unwrap();
        let spatial = app.world().resource::<AiRuntime>().spatial().unwrap();
        assert_eq!(spatial.nav_pub_next_seq(), cursor);
        let flow = &spatial.flow;
        assert_eq!(
            flow.traversal_cost(flow.local_to_cell(0, 1, 4).unwrap()),
            Some(expected)
        );
        assert_eq!(
            flow.traversal_cost(flow.local_to_cell(0, 4, 1).unwrap()),
            Some(1)
        );
    }
}

#[test]
fn falling_baryx_box_carves_its_rotated_footprint_after_landing() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin::baryx(), Nav3dPlugin))
        .unwrap();
    let dt = Duration::from_nanos(16_666_667);
    app.insert_resource(FixedTime::new(dt).unwrap()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh3dQuery::new(Arc::new(square(0., 0., 12.))).unwrap());
    world.spawn((
        RigidBody3d::Static,
        Collider3d::cuboid(Vec3::new(12., 1., 12.)),
        Transform::from_xyz(6., -0.5, 6.),
    ));
    let half_extents = Vec3::new(3., 0.5, 0.25);
    let body = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::cuboid_half(half_extents),
            Velocity3d::default(),
            Transform::from_xyz(6., 4., 6.).with_rotation(nara_core::Quat::from_rotation_y(
                std::f32::consts::FRAC_PI_4,
            )),
            NavObstacle3d {
                carve: true,
                shape: NavObstacleShape3d::Box { half_extents },
                ..Default::default()
            },
        ))
        .id();
    let center = Vec3::new(6., 0., 6.);
    app.step_fixed(dt).unwrap();
    assert!(
        app.world()
            .resource::<NavMesh3dQuery>()
            .project(center, 0.)
            .is_some()
    );
    for _ in 0..120 {
        app.step_fixed(dt).unwrap();
    }
    let pose = app.world().get::<Transform>(body).unwrap();
    assert!((pose.translation.y - 0.5).abs() < 0.05);
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert_eq!(nav.view().dirty_tile_count(), 0);
    assert!(nav.project(center, 0.).is_none());
    assert!(nav.project(center + Vec3::new(1.5, 0., -1.5), 0.).is_none());
    assert!(nav.project(center + Vec3::new(1.5, 0., 1.5), 0.).is_some());
}

#[test]
fn obstacle_island_is_one_shared_rollback_component() {
    use nara_nav::{NavObstacleIsland, hodox::identity::IslandId};
    let mut s = simulation(false, Default::default());
    step(&mut s, 1);
    let obstacle = |s: &Sim| {
        s.runner()
            .app()
            .world()
            .iter_entities()
            .find(|e| e.contains::<NavObstacle2d>())
            .unwrap()
            .id()
    };
    let e = obstacle(&s);
    let mut absent = None;
    s.capture(&mut absent).unwrap();
    let initial = s.runner().canonical_digest().unwrap();
    let mut saved = None;
    let a = NavObstacleIsland(IslandId(10));
    let b = NavObstacleIsland(IslandId(11));
    s.runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(e)
        .insert(a);
    s.capture(&mut saved).unwrap();
    let attached = s.runner().canonical_digest().unwrap();
    assert_ne!(attached, initial);
    for binding in [Some(b), None] {
        let mut entity = s.runner_mut().app_mut().world_mut().unwrap().entity_mut(e);
        if let Some(binding) = binding {
            entity.insert(binding);
        } else {
            entity.remove::<NavObstacleIsland>();
        }
        assert_ne!(s.runner().canonical_digest().unwrap(), attached);
        s.restore(saved.as_ref().unwrap()).unwrap();
        assert_eq!(
            s.runner().app().world().get::<NavObstacleIsland>(e),
            Some(&a)
        );
        assert_eq!(s.runner().canonical_digest().unwrap(), attached);
    }
    let mut bytes = vec![];
    s.encode_checkpoint(&mut bytes).unwrap();
    let mut other = simulation_with_island(false, Default::default(), true);
    other.decode_checkpoint(&bytes).unwrap();
    assert_eq!(
        other
            .runner()
            .app()
            .world()
            .get::<NavObstacleIsland>(obstacle(&other)),
        Some(&a)
    );
    assert_eq!(other.runner().canonical_digest().unwrap(), attached);
    s.restore(absent.as_ref().unwrap()).unwrap();
    assert_eq!(s.runner().canonical_digest().unwrap(), initial);
}
