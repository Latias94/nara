use crate::DemoResult;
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
pub const PIER: Vec3 = Vec3::new(31.5, 0., 8.);
const LANDING: Vec3 = Vec3::new(0.5, 0., 0.);
const RELEASE: u32 = 4;
const OFFSHORE: u32 = 125;
fn wide(v: Vec3) -> Point {
    Point::new(v.x.into(), v.y.into(), v.z.into())
}
fn pose(step: u32) -> IslandPose3d {
    let x = f64::from(step) / 10.;
    let lead = (x - 0.4).max(0.);
    IslandPose3d::new(
        Point::new(34. + x, 0., 8. - lead * lead * 0.025),
        lead * 0.032,
    )
    .unwrap()
}
fn queue(i: usize) -> Transform {
    Transform::from_translation(PIER - Vec3::X * (i as f32 * 0.9))
}
pub fn seat(i: usize) -> Vec3 {
    Vec3::new(
        if i < 2 { 3.15 } else { 1.55 },
        0.,
        if i.is_multiple_of(2) { -1. } else { 1. },
    )
}
pub fn aboard(a: &NavAgent3d) -> bool {
    a.corridor_surfaces()
        .next()
        .is_some_and(|s| s.island == SHIP)
}

#[derive(Clone, Copy)]
pub struct Ferry {
    pub plank: OffMeshLinkId,
    pub riders: [Entity; 4],
    pub distance: u32,
    pub departing: bool,
    pub returning: bool,
}
impl Ferry {
    pub fn mount(w: &mut World) -> DemoResult<Self> {
        let deck = NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::new(
            vec![
                Vec3::new(0., 0., -2.),
                Vec3::new(4., 0., -2.),
                Vec3::new(4., 0., 2.),
                Vec3::new(0., 0., 2.),
            ],
            vec![[0, 1, 2], [0, 2, 3]],
        )?))?;
        let coord = TileCoord(0, 0);
        let mut q = w.resource_mut::<NavMesh3dQuery>();
        q.mount_island(SHIP, pose(0))
            .map_err(|e| format!("mount ferry {e:?}"))?;
        q.mount_tile_on_island(SHIP, coord, deck.view().tile(coord).unwrap().clone())
            .map_err(|e| format!("mount deck {e:?}"))?;
        let desc = OffMeshLinkDesc::new(
            LinkAnchor3d::World(wide(PIER)),
            LinkAnchor3d::IslandLocal {
                island: SHIP,
                point: wide(LANDING),
            },
        )
        .bidirectional(false);
        let plank = q.add_gangplank(
            desc,
            GangplankSettings {
                engage: 3.05,
                release: 3.35,
                min_dwell_ticks: 2,
            },
        )?;
        let riders = std::array::from_fn(|i| w.spawn((queue(i), NavAgent3d::default())).id());
        Ok(Self {
            plank,
            riders,
            distance: 0,
            departing: false,
            returning: false,
        })
    }
    pub fn cycle(&mut self) {
        if self.distance > RELEASE {
            self.departing = false;
            self.returning = true;
        } else if !self.returning {
            self.departing = true;
        }
    }
    pub fn policy(self, w: &World) -> OffMeshLinkPolicy {
        w.resource::<NavMesh3dQuery>()
            .off_mesh_link_policy(self.plank)
            .unwrap()
    }
    pub fn transform(self, w: &World) -> Transform {
        let p = w
            .resource::<NavMesh3dQuery>()
            .view()
            .island(SHIP)
            .unwrap()
            .pose;
        Transform::from_xyz(p.translation.x as f32, 0., p.translation.z as f32)
            .with_rotation(Quat::from_rotation_y(p.yaw_rad as f32))
    }
    pub fn landing(self, w: &World) -> Vec3 {
        self.transform(w).translation + LANDING
    }
    pub fn prepare(&mut self, w: &mut World) -> DemoResult {
        if !self.departing && !self.returning {
            return Ok(());
        }
        let old = self.distance;
        if self.returning {
            self.distance -= 1;
        } else if self.distance == 0 {
            if self.policy(w) != OffMeshLinkPolicy::Open {
                return Ok(());
            }
            let base = self.transform(w).translation;
            let mut ready = true;
            for (i, e) in self.riders.into_iter().enumerate() {
                let mut a = w.get_mut::<NavAgent3d>(e).unwrap();
                if a.motion_mode != MotionMode::Transform {
                    *a = NavAgent3d::autonomous(base + seat(i))
                        .with_speed(3.6)
                        .with_radius(0.)
                        .with_acceleration(0.)
                        .with_stopping_distance(0.);
                }
                ready &= aboard(&a) || a.active_off_mesh_link().is_some_and(|s| s.progress >= 0.35);
            }
            if ready {
                self.distance += 1;
            }
        } else if self.distance < RELEASE
            || (self.policy(w) == OffMeshLinkPolicy::Closed
                && self.riders.iter().all(|&e| {
                    let a = w.get::<NavAgent3d>(e).unwrap();
                    aboard(a) && a.is_finished()
                }))
        {
            self.distance += 1;
        }
        if old == self.distance {
            return Ok(());
        }
        w.resource_mut::<NavMesh3dQuery>()
            .set_island_pose(SHIP, pose(self.distance))
            .map_err(|e| format!("move ferry {e:?}"))?;
        if self.distance == 0 {
            self.returning = false;
            for (i, e) in self.riders.into_iter().enumerate() {
                w.entity_mut(e).insert((queue(i), NavAgent3d::default()));
            }
        } else if self.distance <= RELEASE && !self.returning {
            // Keep the committed fraction while the outer end slides away from the pier.
            let base = self.transform(w).translation;
            w.resource_scope(|w, q: Mut<NavMesh3dQuery>| {
                for (i, e) in self.riders.into_iter().enumerate() {
                    let mut a = w.get_mut::<NavAgent3d>(e).unwrap();
                    if let Some(mut span) = a.active_off_mesh_link() {
                        span.end = base + LANDING;
                        a.set_destination(base + seat(i));
                        let p = a
                            .resume_off_mesh_link_on_query(&q, span)
                            .expect("committed crossing");
                        w.get_mut::<Transform>(e).unwrap().translation = p;
                    }
                }
            });
        }
        if self.distance == OFFSHORE {
            self.departing = false;
        }
        Ok(())
    }
    pub fn finish(self, w: &mut World) {
        for (i, e) in self.riders.into_iter().enumerate() {
            let a = w.get::<NavAgent3d>(e).unwrap();
            if aboard(a) && a.destination().is_some() {
                let p = w.get::<Transform>(e).unwrap().translation;
                let path = w
                    .resource::<NavMesh3dQuery>()
                    .find_path(p, self.transform(w).translation + seat(i), 0.35)
                    .expect("seat on aft deck");
                w.get_mut::<NavAgent3d>(e).unwrap().follow_path(path);
            }
        }
    }
}
