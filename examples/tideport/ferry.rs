//! Ferry passengers use the same fixed-step solver as the quay, outside resident LOD.
use crate::{
    DemoResult,
    scene_visuals::TransitRoutes,
    simulation::TideportSimulation,
    world::{self, AMBER, CREAM, INK, LAND, Model, RED, STEEL},
};
use nara::{
    nav::{
        GangplankSettings,
        hodox::{
            IslandPose3d, LinkAnchor3d, OffMeshLinkDesc,
            identity::{IslandId, TileCoord},
            verim::DVec3 as Point,
        },
    },
    prelude::*,
};
use std::sync::Arc;

pub const SHIP: IslandId = IslandId(1);
const QUAY: Vec3 = Vec3::new(-19., 0., -18.5);
// The navigation datum is the dry quay. Keep the deck on the cooked 1/256 grid.
const FLOOR: f32 = -0.53125;
const LANDING: Vec3 = Vec3::new(-7., FLOOR, 0.);
const SEATS: [Vec3; 4] = [
    Vec3::new(-5.8, FLOOR, -1.25),
    Vec3::new(-5.8, FLOOR, 1.25),
    Vec3::new(-6.65, FLOOR, -1.15),
    Vec3::new(-6.65, FLOOR, 1.15),
];

#[derive(Resource, Clone, Copy)]
pub struct Ferry {
    pub plank: OffMeshLinkId,
    pub riders: [Entity; 4],
    pub ramp: Entity,
}

fn wide(v: Vec3) -> Point {
    Point::new(v.x.into(), v.y.into(), v.z.into())
}
fn narrow(v: Point) -> Vec3 {
    Vec3::new(v.x as f32, v.y as f32, v.z as f32)
}
fn on_deck(pose: IslandPose3d, local: Vec3) -> Vec3 {
    narrow(pose.local_to_world(wide(local)))
}

fn hull(state: &TideportSimulation, routes: &TransitRoutes) -> IslandPose3d {
    let (mut p, q) = state.ferry.sample_pose(&routes.ferry, Vec3::Y);
    // Follow the mean tide in 2 cm increments at berth. Short waves animate the
    // smaller vessels without continually invalidating the passengers' routes.
    p.y = (world::water_level(state.tide_height) * 50.).round() / 50.;
    let forward = q * Vec3::X;
    IslandPose3d::new(wide(p), (-forward.z).atan2(forward.x).into()).expect("finite ferry spline")
}

const WALK_SPEED: f32 = 2.4;

fn walk(goal: Vec3) -> NavAgent3d {
    NavAgent3d::autonomous(goal)
        .with_speed(WALK_SPEED)
        .with_acceleration(0.)
        .with_radius(0.)
        .with_stopping_distance(0.)
        .with_max_snap_distance(0.35)
}

fn queue(i: usize) -> Vec3 {
    QUAY - Vec3::X * (1. + i as f32 * 1.8)
}

pub fn mount(world: &mut World) -> DemoResult {
    let pose = hull(
        world.resource::<TideportSimulation>(),
        world.resource::<TransitRoutes>(),
    );
    let deck = NavMesh3dAsset::new(
        vec![
            Vec3::new(-7.125, FLOOR, -1.625),
            Vec3::new(-5.375, FLOOR, -1.625),
            Vec3::new(-5.375, FLOOR, 1.625),
            Vec3::new(-7.125, FLOOR, 1.625),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )?;
    let deck = NavMesh3dQuery::new(Arc::new(deck))?;
    let coord = TileCoord(0, 0);
    let tile = deck.view().tile(coord).ok_or("missing stern deck")?.clone();
    let plank = {
        let mut nav = world.resource_mut::<NavMesh3dQuery>();
        nav.mount_island(SHIP, pose)
            .map_err(|e| format!("mount ferry {e:?}"))?;
        nav.mount_tile_on_island(SHIP, coord, tile)
            .map_err(|e| format!("mount deck {e:?}"))?;
        let link = OffMeshLinkDesc::new(
            LinkAnchor3d::World(wide(QUAY)),
            LinkAnchor3d::IslandLocal {
                island: SHIP,
                point: wide(LANDING),
            },
        )
        .bidirectional(false);
        let gap = f64::from(QUAY.distance(on_deck(pose, LANDING)));
        nav.add_gangplank(
            link,
            GangplankSettings {
                engage: gap + 0.1,
                release: gap + 0.32,
                min_dwell_ticks: 2,
            },
        )?
    };
    let mut ramp = Model::default();
    ramp.block(-Vec3::Y * 0.09, Vec3::new(1., 0.18, 1.48), STEEL);
    for sign in [-1., 1.] {
        ramp.block(
            Vec3::new(0., 0.04, sign * 0.7),
            Vec3::new(1., 0.12, 0.11),
            AMBER,
        );
        ramp.block(
            Vec3::new(0., 0.79, sign * 0.7),
            Vec3::new(1., 0.07, 0.07),
            CREAM,
        );
        for i in -2..=2 {
            ramp.block(
                Vec3::new(i as f32 * 0.23, 0.4, sign * 0.7),
                Vec3::new(0.008, 0.8, 0.08),
                INK,
            );
        }
    }
    let ramp = ramp.spawn(world, "Ferry gangplank")?;
    world.entity_mut(ramp).insert(Visibility::Hidden);
    let mut riders = [Entity::PLACEHOLDER; 4];
    for (i, rider) in riders.iter_mut().enumerate() {
        let mut coat = Model::default();
        let paint = if i % 2 == 0 { AMBER } else { RED };
        let foot = Vec3::Y * LAND;
        for side in [-1., 1.] {
            coat.block(
                foot + Vec3::new(0., 0.22, side * 0.12),
                Vec3::new(0.24, 0.44, 0.17),
                INK,
            );
            coat.block(
                foot + Vec3::new(0., 0.86, side * 0.29),
                Vec3::new(0.2, 0.54, 0.13),
                paint,
            );
        }
        coat.block(foot + Vec3::Y * 0.79, Vec3::new(0.42, 0.82, 0.52), paint);
        coat.block(foot + Vec3::Y * 0.72, Vec3::new(0.44, 0.09, 0.54), CREAM);
        coat.round(foot + Vec3::Y * 1.36, Vec3::new(0.4, 0.36, 0.4), CREAM);
        coat.round(foot + Vec3::Y * 1.56, Vec3::new(0.48, 0.18, 0.48), paint);
        coat.block(
            foot + Vec3::new(-0.26, 0.92, 0.),
            Vec3::new(0.2, 0.52, 0.38),
            INK,
        );
        *rider = coat.spawn(world, "Ferry evacuee")?;
        world
            .entity_mut(*rider)
            .insert((Transform::from_translation(queue(i)), NavAgent3d::default()));
    }
    world.insert_resource(Ferry {
        plank,
        riders,
        ramp,
    });
    Ok(())
}

// Let the last evacuee start on the sailing signal. Cast off only after all
// four have committed, then hold the hull steady until the crossing drains.
pub fn prepare(world: &mut World) {
    let ferry = *world.resource::<Ferry>();
    let state = world.resource::<TideportSimulation>();
    let speed = WALK_SPEED * state.time_scale;
    let signal = state.sim_seconds >= 500. && state.grant() == CorridorGrant::LaneB;
    let nav = world.resource::<NavMesh3dQuery>();
    let pose = nav.view().island(SHIP).unwrap().pose;
    let open = nav.off_mesh_link_policy(ferry.plank) == Some(OffMeshLinkPolicy::Open);
    let mut ready = true;
    for (i, entity) in ferry.riders.into_iter().enumerate() {
        let mut agent = world.get_mut::<NavAgent3d>(entity).unwrap();
        agent.speed = speed;
        if aboard(&agent) {
            ready &= agent.is_finished();
            continue;
        }
        if let Some(span) = agent.active_off_mesh_link() {
            ready &= open && span.progress >= 0.45;
        } else {
            ready = false;
            if open && (i + 1 < SEATS.len() || signal) && agent.motion_mode != MotionMode::Transform
            {
                *agent = walk(on_deck(pose, SEATS[i])).with_speed(speed);
            }
        }
    }
    world.resource_mut::<TideportSimulation>().ferry.paused = !ready;
}

pub fn aboard(agent: &NavAgent3d) -> bool {
    agent
        .corridor_surfaces()
        .next()
        .is_some_and(|key| key.island == SHIP)
}

pub fn sync_pose(world: &mut World, state: &TideportSimulation, ship: Entity) {
    let requested = hull(state, world.resource::<TransitRoutes>());
    let (pose, moved) = {
        let mut nav = world.resource_mut::<NavMesh3dQuery>();
        // set_island_pose compares against the last publication (1 mm / 0.0001 rad).
        let moved = nav.set_island_pose(SHIP, requested).expect("mounted ferry");
        (nav.view().island(SHIP).unwrap().pose, moved)
    };
    *world.get_mut::<Transform>(ship).unwrap() =
        Transform::from_translation(narrow(pose.translation))
            .with_rotation(Quat::from_rotation_y(pose.yaw_rad as f32));
    let ferry = *world.resource::<Ferry>();
    let end = on_deck(pose, LANDING);
    let delta = end - QUAY;
    let mut ramp = world.get_mut::<Transform>(ferry.ramp).unwrap();
    ramp.translation = QUAY.midpoint(end) + Vec3::Y * LAND;
    ramp.rotation = Quat::from_rotation_arc(Vec3::X, delta.normalize());
    ramp.scale.x = delta.length();
    if moved {
        world.resource_scope(|world, nav: Mut<NavMesh3dQuery>| {
            for (i, entity) in ferry.riders.into_iter().enumerate() {
                let mut agent = world.get_mut::<NavAgent3d>(entity).unwrap();
                if agent.destination().is_none() {
                    continue;
                }
                let crossing = agent.active_off_mesh_link();
                agent.set_destination(on_deck(pose, SEATS[i]));
                // Carry the passenger with the swinging ramp before steering
                // advances the step. Keep the committed fraction on both axes.
                if let Some(mut span) = crossing {
                    span.end = end;
                    let position = agent
                        .resume_off_mesh_link_on_query(&nav, span)
                        .expect("committed ferry crossing");
                    world.get_mut::<Transform>(entity).unwrap().translation = position;
                }
            }
        });
    }
}

pub fn finish(world: &mut World) {
    let ferry = *world.resource::<Ferry>();
    let nav = world.resource::<NavMesh3dQuery>();
    let visible = nav.off_mesh_link_policy(ferry.plank) != Some(OffMeshLinkPolicy::Closed);
    let pose = nav.view().island(SHIP).unwrap().pose;
    *world.get_mut::<Visibility>(ferry.ramp).unwrap() = if visible {
        Visibility::Visible
    } else {
        Visibility::Hidden
    };
    // Replace the world destination once, on landing. A deck-only corridor is
    // carried and re-funnelled by NavAgent3d even after the rider has arrived.
    for (i, entity) in ferry.riders.into_iter().enumerate() {
        let agent = world.get::<NavAgent3d>(entity).unwrap();
        if agent.destination().is_some() && aboard(agent) {
            let p = world.get::<Transform>(entity).unwrap().translation;
            let nav = world.resource::<NavMesh3dQuery>();
            if let Some(path) = nav.find_path(p, on_deck(pose, SEATS[i]), 0.35) {
                world
                    .get_mut::<NavAgent3d>(entity)
                    .unwrap()
                    .follow_path(path);
            }
        }
    }
}

#[cfg(any(test, not(target_arch = "wasm32")))]
mod checkpoint {
    use super::*;

    // No runtime entity, link or surface handles cross the save boundary.
    #[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
    enum Passenger {
        #[schema(discriminant = 0)]
        Waiting,
        #[schema(discriminant = 1)]
        Walking { position: Vec3 },
        #[schema(discriminant = 2)]
        Crossing { progress: f32 },
        #[schema(discriminant = 3)]
        Deck { local: Vec3, arrived: bool },
    }

    #[derive(Clone, Debug, PartialEq, SchemaValue)]
    pub struct Boarding {
        open: bool,
        draining: bool,
        remaining_dwell: u64,
        passengers: Vec<Passenger>,
    }

    impl Boarding {
        #[cfg(all(test, not(target_arch = "wasm32")))]
        pub fn invalid_passenger(&mut self, zero_progress: bool) {
            self.draining = true;
            self.open = false;
            self.passengers[3] = if zero_progress {
                Passenger::Crossing { progress: 0. }
            } else {
                // Inside the coarse record bounds but outside the mounted deck.
                Passenger::Deck {
                    local: Vec3::new(-7.129, FLOOR, 0.),
                    arrived: false,
                }
            };
        }

        pub fn capture(world: &World) -> Self {
            let ferry = world.resource::<Ferry>();
            let nav = world.resource::<NavMesh3dQuery>();
            let pose = nav.view().island(SHIP).unwrap().pose;
            let policy = nav.off_mesh_link_policy(ferry.plank);
            let passengers = ferry
                .riders
                .into_iter()
                .map(|e| {
                    let agent = world.get::<NavAgent3d>(e).unwrap();
                    let position = world.get::<Transform>(e).unwrap().translation;
                    if let Some(span) = agent.active_off_mesh_link() {
                        Passenger::Crossing {
                            progress: span.progress,
                        }
                    } else if aboard(agent) || position.x > world::CHANNEL_LEFT {
                        Passenger::Deck {
                            local: narrow(pose.world_to_local(wide(position))),
                            arrived: agent.is_finished(),
                        }
                    } else if agent.destination().is_some() {
                        Passenger::Walking { position }
                    } else {
                        Passenger::Waiting
                    }
                })
                .collect();
            Self {
                open: policy == Some(OffMeshLinkPolicy::Open),
                draining: policy == Some(OffMeshLinkPolicy::DrainOnly),
                remaining_dwell: nav
                    .gangplank_dwell_remaining(ferry.plank)
                    .expect("mounted ferry"),
                passengers,
            }
        }

        pub fn validate(&self) -> DemoResult {
            if self.passengers.len() != SEATS.len() || (self.open && self.draining) {
                return Err("invalid ferry roster or gate".into());
            }
            for &p in &self.passengers {
                let valid = match p {
                    Passenger::Waiting => true,
                    Passenger::Walking { position } => {
                        position.is_finite()
                            && position.x <= QUAY.x + 0.01
                            && position.x >= queue(SEATS.len() - 1).x - 0.01
                            && (position.z - QUAY.z).abs() < 0.01
                            && position.y.abs() < 0.01
                    }
                    Passenger::Crossing { progress } => {
                        (self.open || (self.draining && progress > 0.))
                            && (0.0..1.0).contains(&progress)
                    }
                    Passenger::Deck { local, .. } => {
                        (-7.13..=-5.37).contains(&local.x)
                            && (local.y - FLOOR).abs() < 0.01
                            && local.z.abs() <= 1.63
                    }
                };
                if !valid {
                    return Err("invalid ferry passenger".into());
                }
            }
            Ok(())
        }

        pub fn stage(
            world: &World,
            state: &TideportSimulation,
            saved: Option<Self>,
        ) -> DemoResult<impl FnOnce(&mut World) + use<>> {
            let ferry = *world.resource::<Ferry>();
            let pose = hull(state, world.resource::<TransitRoutes>());
            let saved = saved.unwrap_or_else(|| Self {
                open: state.ferry.distance == 0.,
                draining: false,
                remaining_dwell: 0,
                passengers: SEATS
                    .map(|local| {
                        if state.ferry.distance > 0. {
                            Passenger::Deck {
                                local,
                                arrived: true,
                            }
                        } else {
                            Passenger::Waiting
                        }
                    })
                    .into(),
            });
            saved.validate()?;
            let policy = if saved.open {
                OffMeshLinkPolicy::Open
            } else if saved.draining {
                OffMeshLinkPolicy::DrainOnly
            } else {
                OffMeshLinkPolicy::Closed
            };
            // Fork the query authority. No publication or passenger escapes a failed load.
            let mut nav = world.resource::<NavMesh3dQuery>().clone();
            if let Some(time) = world.get_resource::<FixedTime>() {
                nav.begin_tick(time.tick());
            }
            nav.set_island_pose(SHIP, pose)
                .map_err(|e| format!("restore ferry {e:?}"))?;
            nav.restore_gangplank(ferry.plank, policy, saved.remaining_dwell)?;
            let pose = nav.view().island(SHIP).ok_or("missing ferry")?.pose;
            let mut staged = Vec::with_capacity(SEATS.len());
            for (i, passenger) in saved.passengers.into_iter().enumerate() {
                let goal = on_deck(pose, SEATS[i]);
                let mut agent = walk(goal);
                let position = match passenger {
                    Passenger::Waiting => {
                        agent = NavAgent3d::default();
                        queue(i)
                    }
                    Passenger::Walking { position } => {
                        let target = if saved.open { goal } else { QUAY };
                        nav.find_path(position, target, 0.01)
                            .ok_or("missing ferry approach")?;
                        position
                    }
                    Passenger::Crossing { progress } => agent.resume_off_mesh_link_on_query(
                        &nav,
                        ActiveOffMeshLink3d {
                            id: ferry.plank,
                            start: QUAY,
                            end: on_deck(pose, LANDING),
                            progress,
                            area: NavAreaId(0),
                            tag: 0,
                        },
                    )?,
                    Passenger::Deck { local, arrived } => {
                        let position = on_deck(pose, local);
                        let target = if arrived { position } else { goal };
                        let path = nav
                            .find_path(position, target, 0.001)
                            .ok_or("missing ferry deck path")?;
                        let position = agent.resume_surface_path(&nav, path)?;
                        if !aboard(&agent) || (arrived && !agent.is_finished()) {
                            return Err("invalid deck binding".into());
                        }
                        position
                    }
                };
                staged.push((
                    ferry.riders[i],
                    agent,
                    Transform::from_translation(position),
                ));
            }
            Ok(move |world: &mut World| {
                *world.resource_mut::<NavMesh3dQuery>() = nav;
                for (entity, agent, pose) in staged {
                    world.entity_mut(entity).insert((agent, pose));
                }
                finish(world);
            })
        }
    }
}
#[cfg(any(test, not(target_arch = "wasm32")))]
pub use checkpoint::Boarding;
