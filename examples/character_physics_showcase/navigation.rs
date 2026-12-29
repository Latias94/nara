use std::f32::consts::FRAC_PI_2;

use nara::{
    nav::{NavTileBakeError, NavTileBakeRequest, NavTileBounds, NavTileError},
    prelude::*,
};

use crate::{
    Arena, DemoResult,
    stage::{FLOOR, FLOOR_LABEL, Finish, Kit, Shape, beam, label, pose},
};

const Y: f32 = 0.12;
pub(crate) const START: Vec3 = Vec3::new(0.78, Y, 4.83);
pub(crate) const GOAL: Vec3 = Vec3::new(11.18, Y, 4.83);
pub(crate) const BARRIER_UP: Vec3 = Vec3::new(6.0, 3.24, 4.35);
pub(crate) const BARRIER_HALF: Vec3 = Vec3::new(0.57, 0.56, 1.48);
const PADDING: f32 = 0.39;
const BAKE_CLEARANCE: f32 = 0.44;
const BAKE_GRID: f32 = 4.0;
const ROUTE_SEGMENTS: usize = 14;

#[derive(Clone, Copy)]
pub(crate) struct Court {
    pub(crate) agent: Entity,
    pub(crate) barrier: Entity,
    pub(crate) floor: Entity,
    route: [Entity; ROUTE_SEGMENTS],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteSegmentState {
    Unset,
    Hidden,
    Visible([[u32; 3]; 2]),
}

#[derive(Resource)]
pub(crate) struct RouteCache([RouteSegmentState; ROUTE_SEGMENTS]);

impl Default for RouteCache {
    fn default() -> Self {
        Self([RouteSegmentState::Unset; ROUTE_SEGMENTS])
    }
}

impl Court {
    pub(crate) fn toggle_barrier(self, world: &mut World) {
        let mut barrier = world.entity_mut(self.barrier);
        if barrier.get::<RigidBody3d>() == Some(&RigidBody3d::Dynamic) {
            barrier.get_mut::<NavObstacle3d>().unwrap().enabled = false;
            barrier.insert((
                RigidBody3d::KinematicPosition,
                Transform::from_translation(BARRIER_UP),
                Velocity3d::default(),
                Teleport3d,
            ));
        } else {
            barrier.insert(RigidBody3d::Dynamic);
        }
    }

    pub(crate) fn draw_route(self, world: &mut World) {
        let agent = world.get::<NavAgent3d>(self.agent).unwrap();
        let feet = world.get::<Transform>(self.agent).unwrap().translation;
        let mut line = [Vec3::ZERO; ROUTE_SEGMENTS + 1];
        let count = agent.remaining().len().min(ROUTE_SEGMENTS);
        line[0] = feet;
        line[1..1 + count].copy_from_slice(&agent.remaining()[..count]);
        world.resource_scope(|world, mut cache: Mut<RouteCache>| {
            for (i, entity) in self.route.into_iter().enumerate() {
                let visible = i < count && line[i].distance_squared(line[i + 1]) > 0.013;
                let next = if visible {
                    RouteSegmentState::Visible([
                        line[i].to_array().map(f32::to_bits),
                        line[i + 1].to_array().map(f32::to_bits),
                    ])
                } else {
                    RouteSegmentState::Hidden
                };
                if cache.0[i] == next {
                    continue;
                }
                let prev = cache.0[i];
                cache.0[i] = next;
                let mut item = world.entity_mut(entity);
                if visible {
                    let lift = Vec3::Y * 0.031;
                    let transform = beam(line[i] + lift, line[i + 1] + lift, 0.058);
                    if matches!(prev, RouteSegmentState::Visible(_)) {
                        item.insert(transform);
                    } else {
                        item.insert((Visibility::Inherited, transform));
                    }
                } else {
                    item.insert(Visibility::Hidden);
                }
            }
        });
    }

    fn enable_when_landed(self, world: &mut World) {
        let gate = self.barrier;
        if world.get::<RigidBody3d>(gate) != Some(&RigidBody3d::Dynamic)
            || world.get::<NavObstacle3d>(gate).unwrap().enabled
        {
            return;
        }
        let on_floor = world
            .resource::<PhysicsWorld3d>()
            .contacts_with(gate)
            .iter()
            .any(|pair| pair.a == self.floor || pair.b == self.floor);
        if on_floor {
            world.get_mut::<NavObstacle3d>(gate).unwrap().enabled = true;
        }
    }
}

pub(crate) fn install(app: &mut App, deterministic: bool) -> DemoResult {
    let config = NavTileConfig {
        tile_size: 3.0,
        tile_border: BAKE_CLEARANCE + 1.0 / BAKE_GRID,
        ..Default::default()
    };
    let mesh = NavMesh3dAsset::new(
        vec![
            Vec3::new(0.0, Y, 0.0),
            Vec3::new(0.0, Y, 9.0),
            Vec3::new(12.0, Y, 9.0),
            Vec3::new(12.0, Y, 0.0),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )?;
    app.insert_resource(TiledNavMesh3d::from_mesh(config, &mesh)?.with_baker(CourtyardBaker))?;
    app.insert_resource(TiledNavMeshBakeSettings {
        deterministic,
        obstacle_change_epsilon: 0.035,
        ..Default::default()
    })?;
    Ok(())
}

/// Cuts the padded landing footprint out of each tile. Rounding out to quarter-meter
/// coordinates gives adjacent tiles the same exactly representable corner coordinates.
struct CourtyardBaker;

impl NavTileBaker for CourtyardBaker {
    fn bake(
        &self,
        _coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        let obstacles: Vec<_> = request
            .obstacles
            .iter()
            .filter(|o| o.carve && o.min.y <= Y + self.obstacle_clearance_height() && o.max.y > Y)
            .map(|o| {
                let min = Vec2::new(o.min.x, o.min.z) - Vec2::splat(BAKE_CLEARANCE);
                let max = Vec2::new(o.max.x, o.max.z) + Vec2::splat(BAKE_CLEARANCE);
                NavTileBounds {
                    min: (min * BAKE_GRID).floor() / BAKE_GRID,
                    max: (max * BAKE_GRID).ceil() / BAKE_GRID,
                }
            })
            .collect();
        let axis = |i: usize| {
            let min = request.bounds.min[i];
            let max = request.bounds.max[i];
            let mut cuts = vec![min, max];
            for obstacle in &obstacles {
                cuts.extend([
                    obstacle.min[i].clamp(min, max),
                    obstacle.max[i].clamp(min, max),
                ]);
            }
            cuts.sort_by(f32::total_cmp);
            cuts.dedup();
            cuts
        };
        let (xs, zs) = (axis(0), axis(1));
        let positions = zs
            .iter()
            .flat_map(|&z| xs.iter().map(move |&x| Vec3::new(x, Y, z)))
            .collect();
        let mut triangles = Vec::new();
        for (row, z) in zs.windows(2).enumerate() {
            for (column, x) in xs.windows(2).enumerate() {
                let middle = Vec2::new(x[0].midpoint(x[1]), z[0].midpoint(z[1]));
                if obstacles
                    .iter()
                    .any(|o| middle.cmpgt(o.min).all() && middle.cmplt(o.max).all())
                {
                    continue;
                }
                let a = (row * xs.len() + column) as u32;
                let b = a + xs.len() as u32;
                triangles.extend([[a, b, a + 1], [a + 1, b, b + 1]]);
            }
        }
        if triangles.is_empty() {
            return Ok(None);
        }
        let mesh = NavMesh3dAsset::new(positions, triangles).map_err(NavTileError::from)?;
        Ok(Some(NavMeshTile3d::new(mesh)))
    }

    fn obstacle_clearance_height(&self) -> f32 {
        0.78
    }
}

pub(crate) fn spawn(world: &mut World, kit: &Kit) -> DemoResult<Court> {
    use Finish::*;
    let floor = kit.solid(
        world,
        Ink,
        Vec3::new(6.0, 0.06, 4.5),
        Vec3::new(12.1, Y, 9.1),
        FLOOR,
    );
    for x in 0..4 {
        for z in 0..3 {
            let center = Vec3::new(x as f32 * 3.0 + 1.5, Y, z as f32 * 3.0 + 1.5);
            let finish = if (x + z) % 2 == 0 { Concrete } else { Pale };
            kit.block(
                world,
                None,
                finish,
                center - Vec3::Y * 0.018,
                Vec3::new(2.95, 0.042, 2.95),
            );
            for offset in [-1.34, 1.34] {
                kit.block(
                    world,
                    None,
                    Teal,
                    center + Vec3::new(offset, 0.008, -1.36),
                    Vec3::new(0.10, 0.010, 0.09),
                );
            }
        }
    }
    kit.block(
        world,
        None,
        Ink,
        Vec3::new(6.0, 0.038, 9.55),
        Vec3::new(12.1, 0.075, 0.96),
    );
    kit.block(
        world,
        None,
        MintLight,
        Vec3::new(0.43, 0.081, 9.55),
        Vec3::new(0.19, 0.012, 0.69),
    );
    label(
        world,
        None,
        "NAV COURT",
        Vec3::new(6.0, 0.085, 9.55),
        0.071,
        WhiteLight,
        FLOOR_LABEL,
    )?;
    for point in [START, GOAL] {
        kit.part(
            world,
            None,
            Shape::Cylinder,
            Teal,
            pose(
                point + Vec3::Y * 0.012,
                Vec3::new(0.93, 0.024, 0.93),
                Quat::IDENTITY,
            ),
        );
        kit.part(
            world,
            None,
            Shape::Ring,
            MintLight,
            pose(
                point + Vec3::Y * 0.026,
                Vec3::new(0.81, 0.19, 0.81),
                Quat::IDENTITY,
            ),
        );
    }
    for z in [1.20, 7.75] {
        let pos = Vec3::new(BARRIER_UP.x, 0.0, z);
        kit.block(
            world,
            None,
            Ink,
            pos + Vec3::Y * 0.21,
            Vec3::new(0.66, 0.41, 0.62),
        );
        kit.part(
            world,
            None,
            Shape::Bevel,
            Teal,
            pose(
                pos + Vec3::Y * 2.14,
                Vec3::new(0.27, 4.02, 0.30),
                Quat::IDENTITY,
            ),
        );
        kit.block(
            world,
            None,
            MintLight,
            pos + Vec3::new(0.145, 3.74, 0.0),
            Vec3::new(0.022, 0.27, 0.13),
        );
    }
    kit.part(
        world,
        None,
        Shape::Bevel,
        Ink,
        pose(
            Vec3::new(BARRIER_UP.x, 4.14, 4.475),
            Vec3::new(0.35, 0.27, 6.83),
            Quat::IDENTITY,
        ),
    );

    let barrier = world
        .spawn((
            Name::new("Droppable navigation barrier"),
            Transform::from_translation(BARRIER_UP),
            Collider3d::Cuboid {
                half_extents: BARRIER_HALF,
            },
            CollisionGroups3d::new(1 << 3, u32::MAX),
            RigidBody3d::KinematicPosition,
            Ccd3d,
            LockedAxes3d {
                lock_translation_x: true,
                lock_translation_z: true,
                lock_rotation_x: true,
                lock_rotation_y: true,
                lock_rotation_z: true,
                ..Default::default()
            },
            Velocity3d::default(),
            NavObstacle3d {
                enabled: false,
                carve: true,
                shape: NavObstacleShape3d::Box {
                    half_extents: BARRIER_HALF,
                },
                padding: PADDING,
            },
        ))
        .id();
    kit.part(
        world,
        Some(barrier),
        Shape::Bevel,
        Orange,
        pose(Vec3::ZERO, BARRIER_HALF * 2.0, Quat::IDENTITY),
    );
    kit.block(
        world,
        Some(barrier),
        Ink,
        Vec3::Y * -0.35,
        Vec3::new(1.149, 0.18, 2.90),
    );
    kit.block(
        world,
        Some(barrier),
        Ink,
        Vec3::Y * 0.33,
        Vec3::new(1.15, 0.29, 2.77),
    );
    for i in -3..=3 {
        let rotations = [Quat::from_rotation_x(0.49), Quat::from_rotation_x(-0.49)];
        for (side, turn) in [-1.0, 1.0].into_iter().zip(rotations) {
            let point = Vec3::new(side * 0.581, -0.34, i as f32 * 0.37);
            kit.part(
                world,
                Some(barrier),
                Shape::Box,
                AmberLight,
                pose(point, Vec3::new(0.014, 0.151, 0.11), turn),
            );
        }
    }
    label(
        world,
        Some(barrier),
        "BARRIER",
        Vec3::new(0.584, 0.32, 0.0),
        0.045,
        WhiteLight,
        Quat::from_rotation_y(FRAC_PI_2),
    )?;

    let mut nav = NavAgent3d::autonomous(GOAL);
    nav.speed = 2.62;
    nav.acceleration = 10.0;
    nav.turn_speed = 13.0;
    nav.radius = 0.27;
    nav.height = 0.84;
    nav.stopping_distance = 0.31;
    nav.time_horizon = 0.28;
    let agent = world
        .spawn((
            Name::new("Autonomous survey rover"),
            Transform::from_translation(START),
            nav,
        ))
        .id();
    let parent = Some(agent);
    kit.part(
        world,
        parent,
        Shape::Bevel,
        Teal,
        pose(Vec3::Y * 0.26, Vec3::new(0.47, 0.29, 0.61), Quat::IDENTITY),
    );
    kit.part(
        world,
        parent,
        Shape::Bevel,
        Pale,
        pose(Vec3::Y * 0.42, Vec3::new(0.45, 0.15, 0.51), Quat::IDENTITY),
    );
    kit.part(
        world,
        parent,
        Shape::Cylinder,
        Alloy,
        pose(
            Vec3::Y * 0.56,
            Vec3::new(0.085, 0.22, 0.085),
            Quat::IDENTITY,
        ),
    );
    kit.part(
        world,
        parent,
        Shape::Ball,
        MintLight,
        pose(Vec3::Y * 0.685, Vec3::splat(0.18), Quat::IDENTITY),
    );
    for x in [-0.246, 0.246] {
        kit.part(
            world,
            parent,
            Shape::Cylinder,
            Rubber,
            pose(
                Vec3::new(x, 0.128, 0.04),
                Vec3::new(0.265, 0.078, 0.265),
                Quat::from_rotation_z(FRAC_PI_2),
            ),
        );
        kit.block(
            world,
            parent,
            WhiteLight,
            Vec3::new(x * 0.66, 0.28, -0.305),
            Vec3::new(0.077, 0.091, 0.023),
        );
    }
    let route_material = MintLight.material();
    let route = std::array::from_fn(|_| {
        world
            .spawn((
                kit.mesh(Shape::Box),
                route_material.clone(),
                pose(Vec3::ZERO, Vec3::splat(0.01), Quat::IDENTITY),
                NotShadowCaster,
                Visibility::Hidden,
            ))
            .id()
    });
    Ok(Court {
        agent,
        barrier,
        floor,
        route,
    })
}

pub(crate) fn register_landing(world: &mut World) {
    world.resource::<Arena>().court.enable_when_landed(world);
}

pub(crate) fn patrol(mut agents: Query<(&Transform, &mut NavAgent3d)>, arena: Res<Arena>) {
    let (pose, mut agent) = agents.get_mut(arena.court.agent).unwrap();
    if agent.is_finished() && !agent.is_partial() {
        let next = if pose.translation.distance(GOAL) < 0.10 {
            START
        } else {
            GOAL
        };
        agent.set_destination(next);
    }
}
