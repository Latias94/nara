use std::sync::Arc;

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor},
    ecs::{bevy_ecs::message::MessageReader, schedule::IntoScheduleConfigs},
    prelude::*,
    render3d::geometry,
};

use crate::{
    GameResult,
    presentation::OutlineGeometry,
    simulation::{AdvanceRun, Phase, Run, RunRestarted},
};

pub(crate) const VAULT_NAV: &str = "0193f300-657f-7000-8000-000000000006";
const HOVER: Vec3 = Vec3::new(0.0, 0.62, 0.0);
const PATROL_SPEED: f32 = 1.35;
pub(crate) const STOPS: [Vec3; 3] = [
    Vec3::new(1.28, 0.0, 3.2),
    Vec3::new(2.52, 0.0, 5.55),
    Vec3::new(-1.65, 0.0, 5.45),
];

#[derive(Resource)]
struct Patrol(Vec<NavPath3d>);

impl Patrol {
    fn start(&self) -> (MaintenanceDrone, NavAgent3d, Transform) {
        let first = &self.0[0];
        let point = first.points()[0];
        let mut agent = NavAgent3d::default().with_motion_mode(MotionMode::Manual);
        agent.follow_path(first.clone());
        let pose = Transform {
            translation: point + HOVER,
            scale: Vec3::new(1.0, 0.50, 1.12),
            ..Default::default()
        };
        (MaintenanceDrone { point, leg: 0 }, agent, pose)
    }
}

#[derive(Component)]
pub(crate) struct MaintenanceDrone {
    point: Vec3,
    leg: usize,
}

pub(crate) fn install(app: &mut App) -> GameResult<()> {
    let world = app.world_mut()?;
    let handle = load_asset_sync::<NavMesh3dAsset>(world, VAULT_NAV.parse()?)?;
    let mesh = world
        .resource::<Assets<NavMesh3dAsset>>()
        .get(handle)
        .ok_or("the cooked maintenance mesh did not load")?;
    let navigation = NavMesh3dQuery::new(Arc::new(mesh.clone()))?;
    let mut routes = Vec::with_capacity(STOPS.len());
    for (index, start) in STOPS.into_iter().enumerate() {
        let end = STOPS[(index + 1) % STOPS.len()];
        let route = navigation.find_path(start, end, 0.26).ok_or_else(|| {
            format!("the maintenance drone has no route from {start:?} to {end:?}")
        })?;
        routes.push(route);
    }
    let routes = Patrol(routes);
    world.spawn((
        Name::new("Patrolling maintenance drone"),
        routes.start(),
        OutlineGeometry::Occluder,
        Mesh3d::from_mesh(geometry::sphere(0.24, 20, 12)?),
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.18, 0.50, 0.60),
            metallic: 0.38,
            roughness: 0.33,
            emissive: nara::core::LinearRgb::new(0.04, 0.70, 0.93),
            ..Default::default()
        })?)),
    ));
    world.insert_resource(navigation);
    world.insert_resource(routes);
    install_patrol(app)?;
    crate::security_door::install(app)?;
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn install_test_patrol(app: &mut App, route: NavPath3d) -> GameResult<Entity> {
    let patrol = Patrol(vec![route]);
    let entity = app.world_mut()?.spawn(patrol.start()).id();
    app.insert_resource(patrol)?;
    install_patrol(app)?;
    Ok(entity)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, nara::ecs::SystemSet)]
pub(crate) struct PatrolStep;

pub(crate) fn install_patrol(app: &mut App) -> GameResult<()> {
    app.add_systems(
        FixedUpdate,
        patrol
            .in_set(PatrolStep)
            .in_set(FixedUpdateSet::Prepare)
            .after(AdvanceRun),
    )?;
    Ok(())
}

fn patrol(
    time: Res<FixedTime>,
    run: Res<Run>,
    routes: Res<Patrol>,
    mut restarts: MessageReader<RunRestarted>,
    mut drones: Query<(&mut MaintenanceDrone, &mut NavAgent3d, &mut Transform)>,
) {
    if !restarts.is_empty() {
        restarts.clear();
        for (mut drone, mut agent, mut pose) in &mut drones {
            (*drone, *agent, *pose) = routes.start();
        }
        return;
    }
    if run.paused || run.phase == Phase::Won {
        return;
    }
    for (mut drone, mut agent, mut pose) in &mut drones {
        if agent.remaining().is_empty() {
            drone.leg = (drone.leg + 1) % routes.0.len();
            agent.follow_path(routes.0[drone.leg].clone());
        }
        let next = agent.advance(drone.point, time.delta().as_secs_f32() * PATROL_SPEED);
        let heading = next - drone.point;
        drone.point = next;
        pose.translation = next + HOVER;
        if heading.x != 0.0 || heading.z != 0.0 {
            pose.rotation = Quat::from_rotation_y((-heading.x).atan2(-heading.z));
        }
    }
}
