use std::sync::Arc;

use nara_app::{App, FixedTime};
use nara_asset::AssetPlugin;
use nara_core::{Vec2, Vec3};
use nara_ecs::Entity;
use nara_nav::{
    MotionMode, Nav2dPlugin, Nav3dPlugin, NavAgent2d, NavAgent3d, NavAreaId, NavAreaMask,
    NavMesh2dAsset, NavMesh2dQuery, NavMesh3dAsset, NavMesh3dQuery, NavPathStatus, NavQueryFilter,
    OffMeshLink2d, OffMeshLink3d, OffMeshLinkId,
};
use nara_scene::spatial::{Transform2d, Transform3d};

const ENTRY: Vec2 = Vec2::new(2., 1.);
const LANDING: Vec2 = Vec2::new(8., 1.);
const GOAL: Vec2 = Vec2::new(9., 1.);

fn xyz(p: Vec2) -> Vec3 {
    Vec3::new(p.x, 0., p.y)
}

// Run the same two banks in XY and XZ. The direct and backup links each have their own
// area, so the cooked XY graph can close them independently of the XZ runtime handles.
struct Crossing {
    app: App,
    agent: Entity,
    bridges: [OffMeshLinkId; 2],
}

impl Crossing {
    fn new(mode: MotionMode) -> Self {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Nav2dPlugin, Nav3dPlugin))
            .unwrap();
        let vertices = [0., 7.]
            .into_iter()
            .flat_map(|x| {
                [
                    Vec2::new(x, 0.),
                    Vec2::new(x + 3., 0.),
                    Vec2::new(x + 3., 4.),
                    Vec2::new(x, 4.),
                ]
            })
            .collect::<Vec<_>>();
        let faces = vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
        let areas = vec![NavAreaId(3), NavAreaId(3), NavAreaId(0), NavAreaId(0)];
        let links = [1, 2].map(|area| {
            let offset = Vec2::Y * (f32::from(area) - 1.) * 2.;
            OffMeshLink2d {
                start: ENTRY + offset,
                end: LANDING + offset,
                area: NavAreaId(area),
                tag: u32::from(area),
                bidirectional: false,
                cost_multiplier: 1.,
                max_snap_distance: 0.,
            }
        });
        let flat = NavMesh2dAsset::new(vertices.clone(), faces.clone())
            .unwrap()
            .with_navigation(areas.clone(), [1.; 64], links.to_vec())
            .unwrap();
        let mesh = NavMesh3dAsset::new(vertices.into_iter().map(xyz).collect(), faces)
            .unwrap()
            .with_areas(areas, [1.; 64])
            .unwrap();
        let mut spatial = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
        let bridges = links.map(|link| {
            spatial
                .add_off_mesh_link(
                    OffMeshLink3d {
                        start: xyz(link.start),
                        end: xyz(link.end),
                        area: link.area,
                        tag: link.tag,
                        bidirectional: false,
                        cost_multiplier: 1.,
                    },
                    0.,
                )
                .unwrap()
        });
        let world = app.world_mut().unwrap();
        world.insert_resource(NavMesh2dQuery::new(Arc::new(flat)).unwrap());
        world.insert_resource(spatial);
        let agent = world
            .spawn((
                Transform2d::from_translation(ENTRY),
                Transform3d::from_translation(xyz(ENTRY)),
                NavAgent2d::autonomous(GOAL)
                    .with_speed(6.)
                    .with_acceleration(0.)
                    .with_radius(0.)
                    .with_arrival_distance(0.001)
                    .with_max_snap_distance(0.1)
                    .with_motion_mode(mode),
                NavAgent3d::autonomous(xyz(GOAL))
                    .with_speed(6.)
                    .with_acceleration(0.)
                    .with_radius(0.)
                    .with_max_snap_distance(0.1)
                    .with_motion_mode(mode),
            ))
            .id();
        Self {
            app,
            agent,
            bridges,
        }
    }

    fn step(&mut self, count: usize) {
        for _ in 0..count {
            self.app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
    }

    fn close(&mut self, index: usize) {
        let world = self.app.world_mut().unwrap();
        assert!(
            world
                .resource_mut::<NavMesh3dQuery>()
                .remove_off_mesh_link(self.bridges[index])
        );
        let mut nav = world.resource_mut::<NavMesh2dQuery>();
        let mut filter = nav.filter().clone();
        filter.area_mask.0 &= !(1 << (index + 1));
        nav.set_filter(filter);
    }

    fn teleport(&mut self, point: Vec2) {
        let world = self.app.world_mut().unwrap();
        world
            .get_mut::<Transform2d>(self.agent)
            .unwrap()
            .translation = point;
        world
            .get_mut::<Transform3d>(self.agent)
            .unwrap()
            .translation = xyz(point);
    }

    fn agents(&self) -> (&NavAgent2d, &NavAgent3d) {
        let world = self.app.world();
        (
            world.get(self.agent).unwrap(),
            world.get(self.agent).unwrap(),
        )
    }

    fn check(&self, status: NavPathStatus) {
        let (flat, spatial) = self.agents();
        assert_eq!(flat.path_status(), status);
        assert_eq!(spatial.path_status(), status);
    }
}

#[test]
fn removing_the_backup_during_retreat_keeps_the_original_safe_anchor() {
    let mut run = Crossing::new(MotionMode::Transform);
    run.step(25);
    run.close(0);
    run.step(2);
    run.check(NavPathStatus::Following);
    let (flat, spatial) = run.agents();
    assert!(flat.velocity().x < 0. && spatial.velocity().x < 0.);
    run.close(1);
    run.step(1);
    run.check(NavPathStatus::Partial);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining()[0], ENTRY);
    assert_eq!(spatial.remaining()[0], xyz(ENTRY));
    assert!(flat.velocity().x < 0. && spatial.velocity().x < 0.);
    run.step(65);
    let (flat, spatial) = run.agents();
    assert!(flat.is_finished() && spatial.is_finished());
    run.check(NavPathStatus::Partial);
}

#[test]
fn confirmed_velocity_landing_precedes_link_removal() {
    let mut run = Crossing::new(MotionMode::Velocity);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining()[0], LANDING);
    assert_eq!(spatial.remaining()[0], xyz(LANDING));
    run.teleport(LANDING);
    run.close(0);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining(), &[GOAL]);
    assert_eq!(spatial.remaining(), &[xyz(GOAL)]);
    assert!(flat.velocity().x > 0. && spatial.velocity().x > 0.);
}

#[test]
fn velocity_controller_at_takeoff_can_choose_a_cheaper_crossing() {
    let mut run = Crossing::new(MotionMode::Velocity);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert_eq!(flat.remaining()[0], LANDING);
    assert_eq!(spatial.remaining()[0], xyz(LANDING));
    let world = run.app.world_mut().unwrap();
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(NavAreaId(1), 50.).unwrap();
    world
        .resource_mut::<NavMesh2dQuery>()
        .set_filter(filter.clone());
    world.resource_mut::<NavMesh3dQuery>().set_filter(filter);
    run.step(1);
    let (flat, spatial) = run.agents();
    assert!(flat.remaining().contains(&(ENTRY + 2. * Vec2::Y)));
    assert!(spatial.remaining().contains(&xyz(ENTRY + 2. * Vec2::Y)));
}

#[test]
fn teleport_to_valid_ground_releases_an_unprojectable_retreat_anchor() {
    let mut run = Crossing::new(MotionMode::Transform);
    run.step(25);
    run.close(0);
    let world = run.app.world_mut().unwrap();
    let mask = NavAreaMask::from_area(NavAreaId(0));
    world.get_mut::<NavAgent2d>(run.agent).unwrap().area_mask = mask;
    world.get_mut::<NavAgent3d>(run.agent).unwrap().area_mask = mask;
    run.step(2);
    run.check(NavPathStatus::WaitingForSurface);
    run.teleport(LANDING);
    // Initial requests outrank the retry. The deferred step must not forget the teleport.
    for _ in 0..32 {
        run.app.world_mut().unwrap().spawn((
            Transform2d::from_translation(LANDING),
            Transform3d::from_translation(xyz(LANDING)),
            NavAgent2d::autonomous(GOAL).with_radius(0.),
            NavAgent3d::autonomous(xyz(GOAL)).with_radius(0.),
        ));
    }
    run.step(1);
    run.check(NavPathStatus::Pending);
    run.step(1);
    run.check(NavPathStatus::Following);
    let (flat, spatial) = run.agents();
    assert!(flat.velocity().x > 0. && spatial.velocity().x > 0.);
    run.step(30);
    run.check(NavPathStatus::Arrived);
}
