use crate::{DemoResult, STEP, ferry::Ferry, flow};
use nara::{
    ai::{AiPlugin, NavFlowGridMapping, NavSpatialBridge3dPlugin},
    nav::NavObstacleShape3d,
    net::reelback_core::EntityKey,
    prelude::*,
};
use std::sync::Arc;

pub const HALF: Vec3 = Vec3::new(1.625, 0.75, 0.625);
pub const NORTH: Vec3 = Vec3::new(2.5, 0., 3.5);
pub const EAST: Vec3 = Vec3::new(19.5, 0., 3.5);
pub const CROWD: usize = 8;
pub const LOCAL: usize = 4;
pub const CREW: usize = 6;

// Shared vertices preserve the actual holes at the shed and the two gate piers.
fn quay() -> DemoResult<NavMesh3dQuery> {
    let mut points = Vec::new();
    let mut faces = Vec::new();
    let mut indices = std::collections::BTreeMap::new();
    for x in (0..32).step_by(2) {
        for z in (0..16).step_by(2) {
            if ((8..16).contains(&x) && (6..10).contains(&z))
                || (x == 22 && !(6..10).contains(&z))
                || (x >= 24 && !(4..12).contains(&z))
            {
                continue;
            }
            let [a, b, c, d] = [(x, z), (x + 2, z), (x + 2, z + 2), (x, z + 2)].map(|pos| {
                *indices.entry(pos).or_insert_with(|| {
                    points.push(Vec3::new(pos.0 as f32, 0., pos.1 as f32));
                    points.len() as u32 - 1
                })
            });
            faces.extend([[a, b, c], [a, c, d]]);
        }
    }
    let mut q = NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::new(points, faces)?))?;
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(NavAreaId(1), 12.)?;
    q.set_filter(filter);
    Ok(q)
}

#[derive(Clone, Copy)]
pub struct Route {
    pub entity: Entity,
    pub from: Vec3,
    pub to: Vec3,
}
impl Route {
    fn spawn(w: &mut World, from: Vec3, to: Vec3, crowd: bool) -> Self {
        let mut agent = NavAgent3d::autonomous(to)
            .with_auto_repath(true)
            .with_speed(if crowd { 3. } else { 2. })
            .with_radius(if crowd { 0.31 } else { 0.23 })
            .with_stopping_distance(0.)
            .with_time_horizon(1.35);
        agent.avoidance_layers = if crowd { 1 } else { 2 };
        agent.avoidance_mask = agent.avoidance_layers;
        Self {
            entity: w.spawn((Transform::from_translation(from), agent)).id(),
            from,
            to,
        }
    }
}
#[derive(Clone, Copy)]
pub struct Cargo {
    pub body: Entity,
    pub footprint: Entity,
    pub hoist: Transform,
}
impl Cargo {
    fn spawn(w: &mut World, i: usize) -> Self {
        let side = if i == 0 { -1. } else { 1. };
        let hoist = Transform::from_xyz(12. + side * 2., 4.25, 13.)
            .with_rotation(Quat::from_rotation_y(-side * std::f32::consts::FRAC_PI_4));
        let body = w
            .spawn((
                hoist,
                RigidBody3d::KinematicPosition,
                Collider3d::cuboid_half(HALF),
                Velocity3d::default(),
            ))
            .id();
        let footprint = w
            .spawn((
                hoist,
                NavObstacle3d {
                    carve: true,
                    enabled: false,
                    shape: NavObstacleShape3d::Box { half_extents: HALF },
                    padding: 0.,
                },
            ))
            .id();
        Self {
            body,
            footprint,
            hoist,
        }
    }
    fn settle(self, w: &mut World) {
        if w.get::<NavObstacle3d>(self.footprint).unwrap().enabled {
            return;
        }
        let t = *w.get::<Transform>(self.body).unwrap();
        let v = w.get::<Velocity3d>(self.body).unwrap();
        if (t.translation.y - HALF.y).abs() > 0.035
            || v.linear.length() > 0.15
            || v.angular.length() > 0.15
        {
            return;
        }
        // Commit once on the cooked grid. Never send solver roll/pitch jitter to the yaw-only carver.
        let yaw = self.hoist.rotation;
        assert!(
            t.rotation.dot(yaw).abs() > 0.999,
            "cargo rotated outside the lift guides"
        );
        let mut p = (t.translation * 256.).round() / 256.;
        p.y = HALF.y;
        *w.get_mut::<Transform>(self.footprint).unwrap() =
            Transform::from_translation(p).with_rotation(yaw);
        w.get_mut::<NavObstacle3d>(self.footprint).unwrap().enabled = true;
    }
}

#[derive(Default, Clone, Copy)]
pub struct Commands {
    pub hazard: bool,
    pub cargo: bool,
    pub ferry: bool,
}

#[derive(Clone, Copy)]
pub struct State {
    pub pending: Commands,
    pub ferry: Ferry,
    pub cargo: [Cargo; 2],
    pub released: bool,
    pub hazard: bool,
    pub routes: [Route; LOCAL + CROWD],
    pub crew: [flow::Crew; CREW],
}

pub struct Yard {
    pub app: App,
    pub state: State,
}
impl Yard {
    pub fn new() -> DemoResult<Self> {
        let mut app = App::new();
        app.add_plugins((
            SpatialPlugin,
            Physics3dPlugin::baryx(),
            Nav3dPlugin,
            AiPlugin,
            NavSpatialBridge3dPlugin,
        ))?;
        app.insert_resource(FixedTime::new(STEP)?)?
            .insert_resource(NavFlowGridMapping::default())?
            .insert_resource(flow::runtime()?)?
            .insert_resource(quay()?)?;
        let w = app.world_mut()?;
        let floor = w
            .spawn((
                RigidBody3d::Static,
                Collider3d::cuboid(Vec3::new(22., 1., 16.)),
                Transform::from_xyz(11., -0.5, 8.),
            ))
            .id();
        let cargo = std::array::from_fn(|i| Cargo::spawn(w, i));
        let mut physics = PhysicsWorld3d::new_networked_baryx(STEP.as_secs_f32())?;
        for (i, e) in [floor, cargo[0].body, cargo[1].body]
            .into_iter()
            .enumerate()
        {
            physics.register_networked_entity(
                e,
                EntityKey::try_from_raw(i as u64 + 1, 1).unwrap(),
                1,
            )?;
        }
        w.insert_resource(physics);
        let ferry = Ferry::mount(w)?;
        let routes = std::array::from_fn(|i| {
            if i < LOCAL {
                let offset = Vec3::Z * [0., 9.5, -1.5, 11.][i];
                let a = NORTH + offset;
                let b = EAST + offset;
                if i < 2 {
                    Route::spawn(w, a, b, false)
                } else {
                    Route::spawn(w, b, a, false)
                }
            } else {
                let j = i - LOCAL;
                let side = if j.is_multiple_of(2) { -1. } else { 1. };
                let z = 8. + if j % 4 < 2 { -0.55 } else { 0.55 };
                Route::spawn(
                    w,
                    Vec3::new(
                        23. + side * (2.5 + (j / 4) as f32 * 1.3),
                        0.,
                        z + side * 0.09,
                    ),
                    Vec3::new(23. - side * 4.75, 0., z + side * 0.09),
                    true,
                )
            }
        });
        Ok(Self {
            app,
            state: State {
                pending: Commands::default(),
                ferry,
                cargo,
                released: false,
                hazard: false,
                routes,
                crew: std::array::from_fn(flow::Crew::new),
            },
        })
    }
    pub fn world(&self) -> &World {
        self.app.world()
    }
    pub fn nav(&self) -> &NavMesh3dQuery {
        self.world().resource()
    }
    pub fn tick(&self) -> u64 {
        self.world().resource::<FixedTime>().tick()
    }
    pub fn hazard(&mut self) {
        self.state.pending.hazard ^= true;
    }
    pub fn drop_or_reset(&mut self) {
        self.state.pending.cargo ^= true;
    }
    pub fn cycle_ferry(&mut self) {
        self.state.pending.ferry = true;
    }
    fn apply_hazard(&mut self) -> DemoResult {
        let mut q = self.app.world_mut()?.resource_mut::<NavMesh3dQuery>();
        if self.state.hazard {
            q.clear_area_overrides()?;
        } else {
            q.set_area_in_bounds(
                Vec3::new(10.01, 0., 0.01),
                Vec3::new(13.99, 0., 5.99),
                NavAreaId(1),
            )?;
        }
        self.state.hazard = !self.state.hazard;
        Ok(())
    }
    fn apply_cargo(&mut self) -> DemoResult {
        let w = self.app.world_mut()?;
        self.state.released = !self.state.released;
        for c in self.state.cargo {
            w.get_mut::<NavObstacle3d>(c.footprint).unwrap().enabled = false;
            w.entity_mut(c.body).insert((
                c.hoist,
                Velocity3d::default(),
                if self.state.released {
                    RigidBody3d::Dynamic
                } else {
                    RigidBody3d::KinematicPosition
                },
            ));
        }
        Ok(())
    }
    pub fn step(&mut self) -> DemoResult {
        let tick = self.tick() + 1;
        self.app
            .world_mut()?
            .resource_mut::<NavMesh3dQuery>()
            .begin_tick(tick);
        let pending = std::mem::take(&mut self.state.pending);
        if pending.hazard {
            self.apply_hazard()?;
        }
        if pending.cargo {
            self.apply_cargo()?;
        }
        if pending.ferry {
            self.state.ferry.cycle();
        }
        let w = self.app.world_mut()?;
        if self.state.released {
            for c in self.state.cargo {
                c.settle(w);
            }
        }
        self.state.ferry.prepare(w)?;
        for r in self.state.routes {
            let mut a = w.get_mut::<NavAgent3d>(r.entity).unwrap();
            if a.is_finished() && a.destination().is_some() {
                let goal = if a.destination() == Some(r.to) {
                    r.from
                } else {
                    r.to
                };
                a.set_destination(goal);
            }
        }
        self.app.step_fixed(STEP)?;
        let w = self.app.world_mut()?;
        w.resource::<PhysicsWorld3d>().networked_step_result()?;
        self.state.ferry.finish(w);
        for crew in &mut self.state.crew {
            crew.advance(w);
        }
        Ok(())
    }
}
