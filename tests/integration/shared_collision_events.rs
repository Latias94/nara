use std::{fmt::Debug, num::NonZeroU32, time::Duration};

use nara::{
    app::{CoreStage, FixedTime, FixedUpdateSet},
    ecs::{IntoScheduleConfigs, Message, MessageReader, Messages, World},
    prelude::*,
};

const STEP: Duration = Duration::from_millis(10);

#[derive(Debug, PartialEq)]
struct TickEvents {
    tick: u64,
    collisions: Vec<CollisionEvent>,
    sensors: Vec<SensorEvent>,
    contacts: Vec<ContactEvent>,
    forces: Vec<ContactForceEvent>,
    areas: Vec<PhysicsAreaEvent>,
}

#[derive(Resource, Default)]
struct EventTrace(Vec<TickEvents>);

#[derive(Resource, Clone, Copy)]
struct Fixture {
    floor: Entity,
    resting: Entity,
    area: Entity,
    occupant: Entity,
    gate: Entity,
    shot: Entity,
}

fn spawn_fixture(world: &mut World) -> Fixture {
    let floor = world
        .spawn((
            Transform2d::from_xy(0.0, -0.5),
            Collider2d::Box {
                half_extents: Vec2::new(2.0, 0.5),
            },
            Transform3d::from_xyz(0.0, -0.5, 0.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(2.0, 0.5, 2.0),
            },
        ))
        .id();
    let balls = |x, y, radius| {
        (
            Transform2d::from_xy(x, y),
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius },
            Transform3d::from_xyz(x, y, 0.0),
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius },
        )
    };
    let resting = world.spawn(balls(0.0, 0.5, 0.5)).id();
    let area = world
        .spawn((
            Transform2d::from_xy(20.0, 0.0),
            Collider2d::Circle { radius: 1.0 },
            Sensor2d,
            PhysicsArea2d::default(),
            Transform3d::from_xyz(20.0, 0.0, 0.0),
            Collider3d::Sphere { radius: 1.0 },
            Sensor3d,
            PhysicsArea3d::default(),
        ))
        .id();
    let occupant = world
        .spawn((
            balls(20.25, 0.0, 0.25),
            GravityScale2d(0.0),
            GravityScale3d(0.0),
        ))
        .id();
    let gate = world
        .spawn((
            Transform2d::from_xy(10.0, 0.0),
            Collider2d::Box {
                half_extents: Vec2::new(0.05, 1.0),
            },
            Sensor2d,
            Transform3d::from_xyz(10.0, 0.0, 0.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.05, 1.0, 1.0),
            },
            Sensor3d,
        ))
        .id();
    let shot = world
        .spawn((
            balls(3.0, 0.0, 0.1),
            Ccd2d,
            Ccd3d,
            GravityScale2d(0.0),
            GravityScale3d(0.0),
            Velocity2d::linear(Vec2::X * 500.0),
            Velocity3d {
                linear: Vec3::X * 500.0,
                ..Default::default()
            },
        ))
        .id();
    Fixture {
        floor,
        resting,
        area,
        occupant,
        gate,
        shot,
    }
}

fn record_tick(
    time: Res<FixedTime>,
    mut trace: ResMut<EventTrace>,
    mut collisions: MessageReader<CollisionEvent>,
    mut sensors: MessageReader<SensorEvent>,
    mut contacts: MessageReader<ContactEvent>,
    mut forces: MessageReader<ContactForceEvent>,
    mut areas: MessageReader<PhysicsAreaEvent>,
) {
    trace.0.push(TickEvents {
        tick: time.tick(),
        collisions: collisions.read().copied().collect(),
        sensors: sensors.read().copied().collect(),
        contacts: contacts.read().copied().collect(),
        forces: forces.read().copied().collect(),
        areas: areas.read().copied().collect(),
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

fn run_batched(ticks_per_frame: u32) -> (Fixture, Vec<TickEvents>) {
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
                (|time: Res<FixedTime>, fixture: Res<Fixture>, mut commands: Commands| {
                    if time.tick() == 3 {
                        commands.entity(fixture.area).despawn();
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
        assert_retained(world, &latest.collisions);
        assert_retained(world, &latest.sensors);
        assert_retained(world, &latest.contacts);
        assert_retained(world, &latest.forces);
        assert_retained(world, &latest.areas);
    }
    let trace = std::mem::take(&mut app.world_mut().unwrap().resource_mut::<EventTrace>().0);
    (fixture, trace)
}

#[test]
fn shared_physics_events_are_equivalent_across_fixed_step_batches() {
    let (fixture, trace) = run_batched(1);
    assert_eq!(run_batched(2).1, trace);
    assert_eq!(run_batched(4).1, trace);
    let [first, crossing, despawn, settled] = trace.as_slice() else {
        panic!("expected four ticks, got {trace:?}");
    };
    let pair = |a: Entity, b: Entity| (a.min(b), a.max(b));
    let (floor_a, floor_b) = pair(fixture.floor, fixture.resting);
    let (area_a, area_b) = pair(fixture.area, fixture.occupant);
    let (gate_a, gate_b) = pair(fixture.gate, fixture.shot);
    let dimensions = [PhysicsDimension::TwoD, PhysicsDimension::ThreeD];
    assert_eq!(
        first.sensors,
        dimensions.map(|dimension| SensorEvent::Entered {
            dimension,
            a: area_a,
            b: area_b
        })
    );
    assert_eq!(
        first.areas,
        dimensions.map(|dimension| PhysicsAreaEvent::Entered {
            dimension,
            area: fixture.area,
            body: fixture.occupant
        })
    );
    assert_eq!(
        crossing.sensors,
        dimensions
            .into_iter()
            .flat_map(|dimension| [
                SensorEvent::Entered {
                    dimension,
                    a: gate_a,
                    b: gate_b
                },
                SensorEvent::Exited {
                    dimension,
                    a: gate_a,
                    b: gate_b
                },
            ])
            .collect::<Vec<_>>()
    );
    assert_eq!(
        despawn.sensors,
        dimensions.map(|dimension| SensorEvent::Exited {
            dimension,
            a: area_a,
            b: area_b
        })
    );
    assert_eq!(
        despawn.collisions,
        dimensions.map(|dimension| CollisionEvent::Stopped {
            dimension,
            a: area_a,
            b: area_b
        })
    );
    assert_eq!(
        despawn.areas,
        dimensions.map(|dimension| PhysicsAreaEvent::Exited {
            dimension,
            area: fixture.area,
            body: fixture.occupant
        })
    );
    assert!(
        settled.collisions.is_empty()
            && settled.sensors.is_empty()
            && settled.contacts.is_empty()
            && settled.areas.is_empty()
    );

    for dimension in dimensions {
        let entered = first
            .contacts
            .iter()
            .find(|event| event.dimension == dimension && (event.a, event.b) == (area_a, area_b))
            .unwrap();
        assert!(entered.started && entered.is_sensor && entered.penetration > 0.0);
        assert!(despawn.contacts.contains(&ContactEvent {
            started: false,
            ..*entered
        }));
        for tick in &trace {
            assert!(
                tick.forces.iter().any(|event| event.dimension == dimension
                    && (event.a, event.b) == (floor_a, floor_b)
                    && event.total_force_magnitude > 0.0),
                "{dimension:?} tick {tick:?}"
            );
        }
    }
    for event in trace.iter().flat_map(|tick| &tick.contacts) {
        if event.dimension == PhysicsDimension::TwoD {
            assert_eq!((event.point.z, event.normal.z), (0.0, 0.0));
        }
    }
}
