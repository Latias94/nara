use std::{fmt::Debug, num::NonZeroU32, time::Duration};

use nara::{
    app::{CoreStage, FixedTime, FixedUpdateSet},
    ecs::{IntoScheduleConfigs, Message, MessageReader, Messages, SystemParam, World},
    prelude::*,
};

const STEP: Duration = Duration::from_millis(10);

#[derive(Debug, PartialEq)]
struct TickEvents {
    tick: u64,
    collisions2d: Vec<CollisionEvent2d>,
    sensors2d: Vec<SensorEvent2d>,
    contacts2d: Vec<ContactEvent2d>,
    forces2d: Vec<ContactForceEvent2d>,
    areas2d: Vec<PhysicsAreaEvent2d>,
    collisions3d: Vec<CollisionEvent3d>,
    sensors3d: Vec<SensorEvent3d>,
    contacts3d: Vec<ContactEvent3d>,
    forces3d: Vec<ContactForceEvent3d>,
    areas3d: Vec<PhysicsAreaEvent3d>,
}

#[derive(Resource, Default)]
struct EventTrace(Vec<TickEvents>);

#[derive(Resource, Clone, Copy)]
struct Fixtures {
    planar: Fixture,
    volume: Fixture,
}

#[derive(Clone, Copy)]
struct Fixture {
    floor: Entity,
    resting: Entity,
    area: Entity,
    occupant: Entity,
    gate: Entity,
    shot: Entity,
}

// Separate transforms prevent either solver from consuming the other's writeback.
fn spawn_fixture(world: &mut World) -> Fixtures {
    let ball = |x, y, radius| {
        (
            Transform::from_xy(x, y),
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius },
        )
    };
    let planar = Fixture {
        floor: world
            .spawn((
                Transform::from_xy(0.0, -0.5),
                Collider2d::Box {
                    half_extents: Vec2::new(2.0, 0.5),
                },
            ))
            .id(),
        resting: world.spawn(ball(0.0, 0.5, 0.5)).id(),
        area: world
            .spawn((
                Transform::from_xy(20.0, 0.0),
                Collider2d::Circle { radius: 1.0 },
                Sensor2d,
                PhysicsArea2d::default(),
            ))
            .id(),
        occupant: world
            .spawn((ball(20.25, 0.0, 0.25), GravityScale2d(0.0)))
            .id(),
        gate: world
            .spawn((
                Transform::from_xy(10.0, 0.0),
                Collider2d::Box {
                    half_extents: Vec2::new(0.05, 1.0),
                },
                Sensor2d,
            ))
            .id(),
        shot: world
            .spawn((
                ball(3.0, 0.0, 0.1),
                Ccd2d,
                GravityScale2d(0.0),
                Velocity2d::linear(Vec2::X * 500.0),
            ))
            .id(),
    };
    let ball = |x, y, radius| {
        (
            Transform::from_xy(x, y),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius },
        )
    };
    let volume = Fixture {
        floor: world
            .spawn((
                Transform::from_xy(0.0, -0.5),
                Collider3d::Cuboid {
                    half_extents: Vec3::new(2.0, 0.5, 2.0),
                },
            ))
            .id(),
        resting: world.spawn(ball(0.0, 0.5, 0.5)).id(),
        area: world
            .spawn((
                Transform::from_xy(20.0, 0.0),
                Collider3d::Sphere { radius: 1.0 },
                Sensor3d,
                PhysicsArea3d::default(),
            ))
            .id(),
        occupant: world
            .spawn((ball(20.25, 0.0, 0.25), GravityScale3d(0.0)))
            .id(),
        gate: world
            .spawn((
                Transform::from_xy(10.0, 0.0),
                Collider3d::Cuboid {
                    half_extents: Vec3::new(0.05, 1.0, 1.0),
                },
                Sensor3d,
            ))
            .id(),
        shot: world
            .spawn((
                ball(3.0, 0.0, 0.1),
                Ccd3d,
                GravityScale3d(0.0),
                Velocity3d {
                    linear: Vec3::X * 500.0,
                    ..Default::default()
                },
            ))
            .id(),
    };
    Fixtures { planar, volume }
}

#[derive(SystemParam)]
struct PhysicsReaders<'w, 's> {
    collisions2d: MessageReader<'w, 's, CollisionEvent2d>,
    sensors2d: MessageReader<'w, 's, SensorEvent2d>,
    contacts2d: MessageReader<'w, 's, ContactEvent2d>,
    forces2d: MessageReader<'w, 's, ContactForceEvent2d>,
    areas2d: MessageReader<'w, 's, PhysicsAreaEvent2d>,
    collisions3d: MessageReader<'w, 's, CollisionEvent3d>,
    sensors3d: MessageReader<'w, 's, SensorEvent3d>,
    contacts3d: MessageReader<'w, 's, ContactEvent3d>,
    forces3d: MessageReader<'w, 's, ContactForceEvent3d>,
    areas3d: MessageReader<'w, 's, PhysicsAreaEvent3d>,
}

fn record_tick(time: Res<FixedTime>, mut trace: ResMut<EventTrace>, mut readers: PhysicsReaders) {
    trace.0.push(TickEvents {
        tick: time.tick(),
        collisions2d: readers.collisions2d.read().copied().collect(),
        sensors2d: readers.sensors2d.read().copied().collect(),
        contacts2d: readers.contacts2d.read().copied().collect(),
        forces2d: readers.forces2d.read().copied().collect(),
        areas2d: readers.areas2d.read().copied().collect(),
        collisions3d: readers.collisions3d.read().copied().collect(),
        sensors3d: readers.sensors3d.read().copied().collect(),
        contacts3d: readers.contacts3d.read().copied().collect(),
        forces3d: readers.forces3d.read().copied().collect(),
        areas3d: readers.areas3d.read().copied().collect(),
    });
}

fn assert_retained<M: Message + Copy + Debug + PartialEq>(world: &World, expected: &[M]) {
    let messages = world.resource::<Messages<M>>();
    assert_eq!(
        messages
            .get_cursor()
            .read(messages)
            .copied()
            .collect::<Vec<_>>(),
        expected
    );
}

fn run_batched(ticks_per_frame: u32) -> (Fixtures, Vec<TickEvents>) {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    let fixture = spawn_fixture(app.world_mut().unwrap());
    app.insert_resource(fixture)
        .unwrap()
        .init_resource::<EventTrace>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            (
                (|time: Res<FixedTime>, fixtures: Res<Fixtures>, mut commands: Commands| {
                    if time.tick() == 3 {
                        commands.entity(fixtures.planar.area).despawn();
                        commands.entity(fixtures.volume.area).despawn();
                    }
                })
                .in_set(FixedUpdateSet::Prepare),
                record_tick.in_set(FixedUpdateSet::Finalize),
            ),
        )
        .unwrap();

    for _ in 0..4 / ticks_per_frame {
        app.step_fixed_batch(STEP, NonZeroU32::new(ticks_per_frame).unwrap())
            .unwrap();
        let world = app.world();
        let latest = world.resource::<EventTrace>().0.last().unwrap();
        assert_retained(world, &latest.collisions2d);
        assert_retained(world, &latest.sensors2d);
        assert_retained(world, &latest.contacts2d);
        assert_retained(world, &latest.forces2d);
        assert_retained(world, &latest.areas2d);
        assert_retained(world, &latest.collisions3d);
        assert_retained(world, &latest.sensors3d);
        assert_retained(world, &latest.contacts3d);
        assert_retained(world, &latest.forces3d);
        assert_retained(world, &latest.areas3d);
    }
    let trace = std::mem::take(&mut app.world_mut().unwrap().resource_mut::<EventTrace>().0);
    (fixture, trace)
}

#[test]
fn typed_physics_events_are_equivalent_across_fixed_step_batches() {
    let (fixture, trace) = run_batched(1);
    assert_eq!(run_batched(2).1, trace);
    assert_eq!(run_batched(4).1, trace);
    let [first, crossing, despawn, settled] = trace.as_slice() else {
        panic!("expected four ticks, got {trace:?}");
    };
    let pair = |a: Entity, b: Entity| (a.min(b), a.max(b));
    macro_rules! check_dimension {
        ($fixture:expr, $collisions:ident, $sensors:ident, $contacts:ident, $forces:ident, $areas:ident, $collision:ident, $sensor:ident, $area:ident, $point:ty) => {
            let fixture = $fixture;
            let (floor_a, floor_b) = pair(fixture.floor, fixture.resting);
            let (area_a, area_b) = pair(fixture.area, fixture.occupant);
            let (gate_a, gate_b) = pair(fixture.gate, fixture.shot);

            assert_eq!(
                first.$sensors,
                [$sensor::Entered {
                    a: area_a,
                    b: area_b
                }]
            );
            assert_eq!(
                first.$areas,
                [$area::Entered {
                    area: fixture.area,
                    body: fixture.occupant
                }]
            );
            assert_eq!(
                crossing.$sensors,
                [
                    $sensor::Entered {
                        a: gate_a,
                        b: gate_b
                    },
                    $sensor::Exited {
                        a: gate_a,
                        b: gate_b
                    },
                ]
            );
            assert_eq!(
                despawn.$sensors,
                [$sensor::Exited {
                    a: area_a,
                    b: area_b
                }]
            );
            assert_eq!(
                despawn.$areas,
                [$area::Exited {
                    area: fixture.area,
                    body: fixture.occupant
                }]
            );
            assert_eq!(
                first.$collisions,
                [$collision::Started {
                    a: floor_a,
                    b: floor_b
                }]
            );
            assert_eq!(
                first.$collisions[0].other(fixture.floor),
                Some(fixture.resting)
            );
            assert!(crossing.$collisions.is_empty());
            assert!(despawn.$collisions.is_empty());
            assert_eq!(first.$contacts.len(), 1);
            let entered = first.$contacts[0];
            assert!(entered.started);
            assert_eq!((entered.a, entered.b), (floor_a, floor_b));
            let point: $point = entered.point;
            assert!(point.is_finite() && entered.normal.is_finite());
            assert!(crossing.$contacts.is_empty() && despawn.$contacts.is_empty());
            assert!(
                settled.$collisions.is_empty()
                    && settled.$sensors.is_empty()
                    && settled.$contacts.is_empty()
                    && settled.$areas.is_empty()
            );
            for tick in &trace {
                assert!(
                    tick.$forces
                        .iter()
                        .any(|event| (event.a, event.b) == (floor_a, floor_b)
                            && event.total_force_magnitude > 0.0),
                    "{tick:?}"
                );
            }
        };
    }
    check_dimension!(
        fixture.planar,
        collisions2d,
        sensors2d,
        contacts2d,
        forces2d,
        areas2d,
        CollisionEvent2d,
        SensorEvent2d,
        PhysicsAreaEvent2d,
        Vec2
    );
    check_dimension!(
        fixture.volume,
        collisions3d,
        sensors3d,
        contacts3d,
        forces3d,
        areas3d,
        CollisionEvent3d,
        SensorEvent3d,
        PhysicsAreaEvent3d,
        Vec3
    );
}
