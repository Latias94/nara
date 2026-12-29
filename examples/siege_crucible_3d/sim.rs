//! One fixed world. Only immutable entity bindings and replay output live outside checkpoints.
use super::*;
use nara::ai::{AiPlugin, AiRuntime, NavSpatialBridge3dPlugin};
use nara_gameplay::GameplayState;

use nara::net::{presentation::Pose3d, reelback_core::EntityKey, rollback::RollbackIdentity};
use nara::physics3d::{Physics3dPlugin, PhysicsWorld3d};

#[derive(Resource)]
pub struct Bodies(pub Vec<Entity>, [Entity; 6]);
#[derive(Clone, Resource, PartialEq)]
pub struct State {
    pub tick: u64,
    pub breach: u64,
    pub launch: u64,
    pub frozen: bool,
    pub game: GameplayState,
    pub poses: Vec<Transform>,
    pub previous: Vec<Transform>,
    pub crossed: usize,
    pub active: usize,
    pub route: bool,
    pub arrows: Vec<(Vec3, Vec2)>,
}
pub fn pose(t: Transform) -> Pose3d {
    Pose3d {
        position: t.translation,
        rotation: t.rotation,
    }
}
pub fn identity(i: usize) -> RollbackIdentity {
    RollbackIdentity(EntityKey::try_from_raw(i as u64 + 1, 1).unwrap())
}
pub fn runner(receiver: bool) -> DemoResult<RollbackWorldRunner> {
    let mut app = App::new();
    install_physics(&mut app)?;
    app.add_plugins((
        InputPlugin,
        SpatialPlugin,
        Physics3dPlugin::baryx(),
        Nav3dPlugin,
        AiPlugin,
        NavSpatialBridge3dPlugin,
    ))?;
    let (runtime, game) = combat::setup()?;
    let w = app.world_mut()?;
    let mut ids = vec![];
    let mut poses = vec![];
    let mut spawn = |position, shape, body| -> DemoResult {
        let id = identity(ids.len());
        let pose = Transform::from_translation(position);
        let e = w
            .spawn((
                id,
                id.spatial_identity(),
                pose,
                body,
                shape,
                Velocity3d::default(),
            ))
            .id();
        w.resource_mut::<PhysicsWorld3d>()
            .register_networked_entity(e, id.0, 1)?;
        ids.push(e);
        poses.push(pose);
        Ok(())
    };
    for i in 0..=HERO {
        spawn(
            start(i),
            Collider3d::sphere(0.31),
            RigidBody3d::KinematicVelocity,
        )?;
    }
    spawn(start(ROCK), Collider3d::sphere(0.5), RigidBody3d::Dynamic)?;
    for i in SLAB..BODIES {
        spawn(
            start(i),
            Collider3d::cuboid(Vec3::new(0.99, 4., 0.42)),
            RigidBody3d::Dynamic,
        )?;
    }
    for (p, size) in [
        (Vec3::new(0., -0.5, 0.), Vec3::new(30., 1., 32.)),
        (Vec3::new(-2., 1., -11.), Vec3::new(1.4, 2., 1.4)),
        (Vec3::new(-8., 2., 0.), Vec3::new(10., 4., 2.)),
        (Vec3::new(8., 2., 0.), Vec3::new(10., 4., 2.)),
    ] {
        spawn(p, Collider3d::cuboid(size), RigidBody3d::Static)?;
    }
    // Standalone Hodox carves cylinder bounds. Six adjacent leaves avoid
    // masking the whole approach with one gate-wide bounding circle.
    let gate = std::array::from_fn(|i| {
        let id = identity(ids.len() + i);
        w.spawn((
            id,
            id.spatial_identity(),
            Transform::from_xyz(i as f32 - 2.5, 1., 0.),
            NavObstacle3d {
                carve: true,
                ..NavObstacle3d::cylinder(0.54, 3.)
            },
        ))
        .id()
    });
    poses.truncate(BODIES);
    w.insert_resource(Bodies(ids, gate));

    w.insert_resource(runtime);
    if receiver {
        w.init_resource::<sound::Batch>();
    }
    w.insert_resource(State {
        tick: 0,
        launch: 0,
        breach: 0,
        frozen: false,
        game,
        previous: poses.clone(),
        poses,
        crossed: 0,
        active: 0,
        route: false,
        arrows: vec![],
    });
    tactics::install(&mut app)?;
    app.add_systems(
        FixedUpdate,
        plan.in_set(FixedSimSet::NavPlan).before(Nav3dUpdateSet),
    )?
    .add_systems(FixedUpdate, motion.in_set(FixedSimSet::GameplayIntent))?
    .add_systems(
        FixedUpdate,
        observe
            .in_set(FixedUpdateSet::Simulate)
            .after(FixedSimSet::PhysicsStep),
    )?;
    let mut r = RollbackWorldRunner::new(app)?;
    r.register_resource::<State>("bastion.v1", |s, d| {
        d.push_u64(s.tick);
        d.push_u64(s.breach);
        d.push_u64(s.launch);
        d.push_bool(s.frozen);
        d.push_bool(s.route);
        for t in &s.poses {
            d.push_vec3(t.translation)?;
            for x in t.rotation.to_array() {
                d.push_f32(x)?;
            }
        }
        combat::encode(&s.game, d)?;
        Ok(())
    })?;
    r.require_coverage(false)?;
    Ok(r)
}
fn plan(w: &mut World) -> SystemResult {
    let seat = w
        .resource::<FixedActionState>()
        .for_seat(InputSeatId::new(1));
    let orders = Orders {
        drive: seat.axis_2d("drive"),
        fire: seat.pressed("fire"),
        strike: seat.pressed("strike"),
    };
    let mut state = w.resource::<State>().clone();
    state.tick += 1;
    let tick = state.tick;
    let impact = state.fight(w.resource(), orders)?;
    if state.breach == tick {
        for gate in w.resource::<Bodies>().1 {
            w.get_mut::<NavObstacle3d>(gate).unwrap().enabled = false;
        }
    }
    let mut cues = vec![];
    if impact {
        cues.push(sound::Cue(tick, 0));
    }
    if state.breach == tick {
        w.resource_mut::<StagedEffects>().emit(
            identity(HERO).0,
            "gate.breached",
            tick.to_le_bytes().to_vec(),
        )?;
        cues.push(sound::Cue(tick, 1));
    }
    if let Some(mut batch) = w.get_resource_mut::<sound::Batch>() {
        batch.0.push((tick, cues));
    }
    tactics::orders(w, &state)?;
    w.insert_resource(state);
    Ok(())
}
fn motion(
    s: Res<State>,
    ids: Res<Bodies>,
    input: Res<FixedActionState>,
    mut bodies: Query<(&mut Velocity3d, Option<&NavAgent3d>)>,
) {
    let drive = input.for_seat(InputSeatId::new(1)).axis_2d("drive");
    for (i, &entity) in ids.0.iter().take(BODIES).enumerate() {
        let (mut v, nav) = bodies.get_mut(entity).unwrap();
        if let Some(nav) = nav {
            let n = nav.velocity();
            v.linear = if s.frozen {
                Vec3::ZERO
            } else {
                Vec3::new(n.x, 0., n.z)
            };
        } else if i == HERO {
            let p = s.poses[i].translation;
            let dt = FixedTime::DEFAULT_TIMESTEP.as_secs_f32();
            let mut next = p + Vec3::new(-drive.x, 0., drive.y) * 6. * dt;
            next.x = next.x.clamp(-2.65, 2.65);
            next.z = next.z.clamp(-12., if s.breach > 0 { 10. } else { -0.7 });
            v.linear = if s.frozen {
                Vec3::ZERO
            } else {
                (next - p) / dt
            };
        } else if i == ROCK && s.launch == s.tick {
            v.linear = Vec3::new(4., 2.8, 21.);
        } else if i >= SLAB && s.breach == s.tick {
            let x = start(i).x;
            v.linear = Vec3::new(x.signum() * 4., 4. + x.abs(), 7. - x.abs());
            v.angular = Vec3::new(3., x, -x.signum() * 2.);
        }
    }
}
fn observe(w: &mut World) -> SystemResult {
    w.resource::<PhysicsWorld3d>().networked_step_result()?;
    let ids = w.resource::<Bodies>();
    let poses: Vec<_> = ids.0[..BODIES]
        .iter()
        .map(|&e| *w.get::<Transform>(e).unwrap())
        .collect();
    let ai = w.resource::<AiRuntime>();
    let active = ai.kernel().committed_slots().len();
    let field = ai.spatial().unwrap();
    let mut arrows = vec![];
    for z in (-12..=10).step_by(2) {
        for x in (-8..=8).step_by(2) {
            let p = Vec3::new(x as f32 + 0.5, 0.1, z as f32 + 0.5);
            if let Some(v) = tactics::arrow(field, p) {
                arrows.push((p, v));
            }
        }
    }
    let route = w
        .resource::<NavMesh3dQuery>()
        .find_path(Vec3::new(0., 0.32, -3.), Vec3::new(0., 0.32, 3.), 0.1)
        .is_some();
    let mut s = w.resource_mut::<State>();
    s.active = active;
    s.route = route;
    s.arrows = arrows;
    s.previous = std::mem::replace(&mut s.poses, poses);
    s.crossed = s.poses[..ATTACKERS]
        .iter()
        .filter(|p| p.translation.z > 0.)
        .count();
    if s.route != (s.breach > 0) {
        return Err("gate and navigation topology disagree".into());
    }
    if s.breach == 0 && s.crossed > 0 {
        return Err("troops crossed a sealed gate".into());
    }
    Ok(())
}

fn install_physics(app: &mut App) -> DemoResult {
    let dt = FixedTime::DEFAULT_TIMESTEP;
    // Baryx construction in debug builds exceeds the Windows main-thread stack.
    // Only transfer the physics resource. The app and window stay on the main thread.
    let create = move || PhysicsWorld3d::new_networked_baryx(dt.as_secs_f32());
    #[cfg(windows)]
    let mut physics = std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(create)?
        .join()
        .map_err(|_| "Baryx construction failed")??;
    #[cfg(not(windows))]
    let mut physics = create()?;
    physics.set_gravity(Vec3::NEG_Y * 9.81)?;
    app.insert_resource(physics)?;
    Ok(())
}
