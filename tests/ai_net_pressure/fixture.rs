use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, World};
use nara_input::{
    ActionContext, ActionId, ActionValue, FixedActionState, InputPlugin, InputSeatId,
    RecordedActions,
};
use nara_net::{
    input::QuantizedInputFrame,
    reelback_core::*,
    rollback::{NaraSimulation, RollbackWorldRunner},
};
use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsWorld3d, RigidBody3d, Velocity3d};
use nara_scene::spatial::{SpatialPlugin, Transform};
use std::time::Duration;

pub const SEED: u64 = 0x4457_0005;
pub const TICKS: u64 = 360;
pub const DT: Duration = Duration::from_nanos(16_666_667);
pub type Input = QuantizedInputFrame;
pub type Sim = NaraSimulation<Input>;
pub const AGENT: usize = 21;
pub fn key(i: usize) -> EntityKey {
    EntityKey::try_from_raw(i as u64 + 1, 1).unwrap()
}
pub fn script(frame: u64) -> [Input; 2] {
    [0, 1].map(|seat| {
        if (frame / (5 + seat)) % 2 == seat {
            return Input::default();
        }
        let actions = RecordedActions::from_parts(
            [(
                InputSeatId::new(seat as u32),
                ActionId::new("thrust").unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )],
            [],
            [],
        )
        .unwrap();
        Input::from_recorded_actions(&actions, false, vec![]).unwrap()
    })
}
pub fn world(sim: &Sim) -> &World {
    sim.runner().app().world()
}
pub fn world_mut(sim: &mut Sim) -> &mut World {
    sim.runner_mut().app_mut().world_mut().unwrap()
}
pub fn sleepers(physics: &PhysicsWorld3d) -> usize {
    let host = physics.networked_host().unwrap();
    (1..=20)
        .filter(|&i| {
            !host
                .world()
                .is_body_awake(host.body_id(key(i)).unwrap())
                .unwrap()
        })
        .count()
}
// Keep the engine clock absolute through warmup, prediction and settlement.
pub fn runner(install: impl FnOnce(&mut App)) -> (RollbackWorldRunner, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((InputPlugin, SpatialPlugin, Physics3dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    let mut physics = PhysicsWorld3d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    assert!(physics.is_networked_baryx());
    physics.set_gravity(Vec3::NEG_Y * 9.81).unwrap();
    let mut ids = vec![];
    let mut spawn = |position: Vec3, shape, body| {
        let e = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::from_xyz(position.x, position.y, position.z),
                body,
                shape,
                Velocity3d::default(),
            ))
            .id();
        physics
            .register_networked_entity(e, key(ids.len()), 1)
            .unwrap();
        ids.push(e);
    };
    spawn(
        Vec3::NEG_Y * 0.5,
        Collider3d::cuboid(Vec3::new(100., 1., 100.)),
        RigidBody3d::Static,
    );
    for column in 0..4 {
        for level in 0..5 {
            spawn(
                Vec3::new(column as f32 * 3., 0.51 + level as f32 * 1.01, -15.),
                Collider3d::cuboid(Vec3::ONE),
                RigidBody3d::Dynamic,
            );
        }
    }
    // Eight AI agents, plus one player controlled by each seat.
    for i in 0..10 {
        spawn(
            Vec3::new(0., 0.5, i as f32),
            Collider3d::sphere(0.45),
            RigidBody3d::Dynamic,
        );
    }
    app.insert_resource(physics).unwrap();
    let players = [ids[AGENT + 8], ids[AGENT + 9]];
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |w: &mut World| {
            for (seat, e) in players.into_iter().enumerate() {
                let pressed = w
                    .resource::<FixedActionState>()
                    .for_seat(InputSeatId::new(seat as u32))
                    .pressed("thrust");
                w.get_mut::<Velocity3d>(e).unwrap().linear.x = if pressed { 2. } else { -2. };
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    install(&mut app);
    let mut r = RollbackWorldRunner::new(app).unwrap();
    for step in 0..600 {
        r.step(DT, Default::default()).unwrap();
        let asleep = sleepers(r.app().world().resource());
        if step == 0 {
            assert_eq!(asleep, 0);
        }
        if asleep == 20 {
            break;
        }
    }
    assert_eq!(sleepers(r.app().world().resource()), 20);
    (r, ids)
}
