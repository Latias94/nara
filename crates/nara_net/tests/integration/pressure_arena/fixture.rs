use super::spatial::{SpatialPlugin, Transform};
use nara_app::{App, CoreStage, FixedSimSet, FixedTime};
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, World};
use nara_input::{
    ActionContext, ActionId, ActionValue, FixedActionState, InputPlugin, InputSeatId,
    RecordedActions,
};
use nara_net::{
    NetError,
    input::QuantizedInputFrame,
    reelback_core::*,
    rollback::{NaraEffect, NaraSimulation, NaraSnapshot, RollbackWorldRunner, StagedEffects},
    rooms::{ArenaBackend, SettlementCoordinator},
    schema::HostManifest,
};
use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsWorld3d, RigidBody3d, Velocity3d};
use std::time::Duration;

pub const SEED: u64 = 0x4457_0005;
pub const TICKS: u64 = 360;
pub const DT: Duration = Duration::from_nanos(16_666_667);
pub type Input = QuantizedInputFrame;
// Translate the match epoch only. Physics, ECS and portable clocks remain in lockstep.
pub struct Sim {
    pub inner: NaraSimulation<Input>,
    pub origin: u64,
}
impl Sim {
    pub fn step_standalone(
        &mut self,
        frame: BeforeFrame,
        inputs: &[Input],
    ) -> Result<(), NetError> {
        self.inner
            .step_standalone(BeforeFrame(self.origin + frame.0), inputs)
    }
    pub fn new(r: RollbackWorldRunner) -> Result<Self, NetError> {
        Ok(Self {
            origin: r.tick()?,
            inner: NaraSimulation::new(r)?,
        })
    }
}
impl RollbackBackend for Sim {
    type Effect = NaraEffect;
    type Input = Input;
    type Snapshot = NaraSnapshot;
    type Error = NetError;
    fn tick(&self) -> Result<BeforeFrame, NetError> {
        Ok(BeforeFrame(self.inner.tick()?.0 - self.origin))
    }
    fn capture(&mut self, s: &mut Option<NaraSnapshot>) -> Result<(), NetError> {
        self.inner.capture(s)
    }
    fn restore(&mut self, s: &NaraSnapshot) -> Result<(), NetError> {
        self.inner.restore(s)
    }
    fn recycle_slot(&mut self, s: &mut Option<NaraSnapshot>) {
        self.inner.recycle_slot(s)
    }
    fn state_digest(&self) -> Result<[u8; 32], NetError> {
        self.inner.state_digest()
    }
    fn step(
        &mut self,
        f: BeforeFrame,
        i: &[Input],
        ctx: &mut StepContext<'_, NaraEffect>,
    ) -> Result<(), NetError> {
        self.inner.step(BeforeFrame(self.origin + f.0), i, ctx)
    }
}

impl ArenaBackend for Sim {
    fn register_host(
        &mut self,
        m: &HostManifest,
        c: &mut SettlementCoordinator,
    ) -> Result<(), NetError> {
        self.inner.register_host(m, c)
    }
    fn validate_input(i: &Input, player: usize, players: usize) -> Result<(), NetError> {
        nara_net::input::NetworkInput::validate_arena_input(i, player, players)
    }
    fn needs_resync(&self) -> bool {
        self.inner.needs_resync()
    }
    fn checkpoint_tainted(&self) -> bool {
        self.inner.is_tainted()
    }
    fn local_committed(&mut self, i: &Input) -> Result<(), NetError> {
        self.inner.commit_local(i)
    }
}
pub const PLAYER: usize = 21;
pub const AGENT: usize = 23;
const SHOT: usize = AGENT + 8;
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
    sim.inner.runner().app().world()
}
pub fn world_mut(sim: &mut Sim) -> &mut World {
    sim.inner.runner_mut().app_mut().world_mut().unwrap()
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
// The four stacks are isolated from the duel. Each dynamic participant has a stable key.
pub fn runner(install: impl FnOnce(&mut App)) -> (RollbackWorldRunner, Vec<Entity>) {
    let mut app = App::new();
    app.add_plugins((InputPlugin, SpatialPlugin, Physics3dPlugin::baryx()))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    let mut physics = PhysicsWorld3d::new_networked_baryx(DT.as_secs_f32()).unwrap();
    assert!(physics.is_networked_baryx());
    physics.set_gravity(Vec3::new(0., -9.81, 0.)).unwrap();
    let mut entities = vec![];
    for i in 0..SHOT + 16 {
        let (pos, shape) = match i {
            0 => (
                Vec3::new(0., -0.5, 0.),
                Collider3d::cuboid(Vec3::new(100., 1., 100.)),
            ),
            1..=20 => (
                Vec3::new(
                    ((i - 1) / 5) as f32 * 3.,
                    0.51 + ((i - 1) % 5) as f32 * 1.01,
                    -15.,
                ),
                Collider3d::cuboid(Vec3::ONE),
            ),
            _ => (
                Vec3::new(0., 0.5, (i - PLAYER) as f32),
                Collider3d::sphere(if i < SHOT { 0.45 } else { 0.15 }),
            ),
        };
        let body = if i == 0 {
            RigidBody3d::Static
        } else {
            RigidBody3d::Dynamic
        };
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform::from_xyz(pos.x, pos.y, pos.z),
                body,
                shape,
                Velocity3d::default(),
            ))
            .id();
        physics
            .register_networked_entity(entity, key(i), 1)
            .unwrap();
        entities.push(entity);
    }
    app.insert_resource(physics).unwrap();
    let ids = entities.clone();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |w: &mut World| {
            if !w.contains_resource::<StagedEffects>() {
                return;
            }
            let tick = w.resource::<FixedTime>().tick();
            for seat in 0..2 {
                let pressed = w
                    .resource::<FixedActionState>()
                    .for_seat(InputSeatId::new(seat as u32))
                    .pressed("thrust");
                let speed = if pressed { 3. } else { -3. };
                w.get_mut::<Velocity3d>(ids[PLAYER + seat])
                    .unwrap()
                    .linear
                    .x = speed;
                if tick % 10 == 1 {
                    w.get_mut::<Velocity3d>(ids[SHOT + (tick as usize / 10 + seat * 8) % 16])
                        .unwrap()
                        .linear = Vec3::new(speed * 2., 2., 0.);
                }
            }
            w.resource_mut::<StagedEffects>()
                .emit(key(PLAYER), "duel", tick.to_le_bytes().to_vec())
                .unwrap();
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    install(&mut app);
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let mut seen_awake = false;

    for _ in 0..600 {
        runner.step(DT, Default::default()).unwrap();
        let asleep = sleepers(runner.app().world().resource());
        seen_awake |= asleep == 0;
        if asleep == 20 {
            break;
        }
    }
    let physics = runner.app().world().resource::<PhysicsWorld3d>();
    assert!(seen_awake);
    assert_eq!(sleepers(physics), 20);
    for (i, &e) in entities.iter().enumerate().take(21).skip(1) {
        let y = runner
            .app()
            .world()
            .get::<Transform>(e)
            .unwrap()
            .translation
            .y;
        assert!(
            (y - (0.5 + ((i - 1) % 5) as f32)).abs() < 0.1,
            "unsettled stack {i}: {y}"
        );
    }

    (runner, entities)
}
