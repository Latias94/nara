use nara::prelude::*;

use crate::{
    DemoResult,
    sim_lod::{RESIDENT_COUNT, ResidentEntities, ResidentRecord, TIER_LIVE},
    simulation::TideportSimulation,
    world::{TideportCamera, TideportWorld},
};

#[derive(Resource, Clone)]
pub struct TransitRoutes {
    pub train: Spline3d,
    pub ferry: Spline3d,
}

#[derive(Resource, Clone, Copy, Debug)]
pub struct SceneVisuals {
    pub bridge: Entity,
    pub train: Entity,
    pub ferry: Entity,
    pub residents: Entity,
}

pub fn spawn(world: &mut World, _: &TideportWorld) -> DemoResult {
    let train = Spline3d::try_catmull_rom(
        [
            Vec3::new(-76.0, 2.0, 5.0),
            Vec3::new(-35.0, 2.0, 5.0),
            Vec3::new(-18.0, 2.0, 0.0),
            Vec3::new(18.0, 2.0, 0.0),
            Vec3::new(36.0, 2.0, -4.0),
            Vec3::new(76.0, 2.0, -4.0),
        ],
        CatmullRomKind::Chordal,
        false,
    )?;
    let ferry = Spline3d::try_catmull_rom(
        [
            Vec3::new(0.0, 0.2, -62.0),
            Vec3::new(0.0, 0.2, -20.0),
            Vec3::new(0.0, 0.2, 20.0),
            Vec3::new(0.0, 0.2, 62.0),
        ],
        CatmullRomKind::Chordal,
        false,
    )?;
    let train_start = train.sample_at_distance(0.0);
    let ferry_start = ferry.sample_at_distance(0.0);
    world.insert_resource(TransitRoutes { train, ferry });

    let bridge = world
        .spawn((
            Name::new("Single bascule drawbridge"),
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
            StandardMaterial::matte(Color::rgb(0.18, 0.21, 0.24), 0.62),
            Transform3d {
                translation: Vec3::new(0.0, 1.8, 0.0),
                scale: Vec3::new(36.0, 0.65, 4.5),
                ..Default::default()
            },
        ))
        .id();
    let train = world
        .spawn((
            Name::new("Last train"),
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
            StandardMaterial::matte(Color::rgb(0.84, 0.20, 0.10), 0.42),
            Transform3d {
                translation: train_start,
                scale: Vec3::new(11.0, 2.6, 2.8),
                ..Default::default()
            },
        ))
        .id();
    let ferry = world
        .spawn((
            Name::new("Passenger ferry"),
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
            StandardMaterial::matte(Color::rgb(0.92, 0.91, 0.84), 0.35),
            Transform3d {
                translation: ferry_start,
                scale: Vec3::new(12.5, 3.0, 4.8),
                ..Default::default()
            },
        ))
        .id();

    let resident_mesh = geometry::cylinder(0.22, 1.0, 12)?;
    let instances =
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); RESIDENT_COUNT])?;
    let residents = world
        .spawn((
            Name::new("512 resident simulation LOD instances"),
            MultiMesh3d::from_mesh(resident_mesh, instances),
            StandardMaterial::matte(Color::rgb(0.96, 0.64, 0.24), 0.78),
        ))
        .id();
    world.insert_resource(SceneVisuals {
        bridge,
        train,
        ferry,
        residents,
    });
    sync(world);
    Ok(())
}

pub fn sync(world: &mut World) {
    let handles = *world.resource::<SceneVisuals>();
    world.resource_scope(|world, state: Mut<TideportSimulation>| {
        let routes = world.resource::<TransitRoutes>();
        let train_pose = state.train.sample_pose(&routes.train, Vec3::Y);
        let ferry_pose = state.ferry.sample_pose(&routes.ferry, Vec3::Y);
        if let Some(mut bridge) = world.get_mut::<Transform3d>(handles.bridge) {
            let angle = state.bridge.progress() * 1.12;
            let half_span = 18.0;
            let pivot = Vec3::new(-half_span, 1.8, 0.0);
            let rot = Quat::from_rotation_z(angle);
            bridge.rotation = rot;
            bridge.translation = pivot + rot * Vec3::new(half_span, 0.0, 0.0);
        }
        if let Some(mut train) = world.get_mut::<Transform3d>(handles.train) {
            train.translation = train_pose.0 + Vec3::Y * 1.2;
            train.rotation = train_pose.1;
        }
        if let Some(mut ferry) = world.get_mut::<Transform3d>(handles.ferry) {
            let wave_phase = state.sim_seconds * (1.0 + state.tide_height * 0.35);
            ferry.translation =
                ferry_pose.0 + Vec3::Y * (0.14 + 0.20 * state.tide_height) * wave_phase.sin();
            ferry.rotation = ferry_pose.1
                * Quat::from_rotation_z(0.035 * wave_phase.cos())
                * Quat::from_rotation_x(0.025 * wave_phase.sin());
        }
        if let Some(mut multi) = world.get_mut::<MultiMesh3d>(handles.residents) {
            multi
                .instances
                .sync_slots(0, state.residents.iter().map(resident_instance))
                .expect("validated resident roster fits the instance batch");
        }
    });
}

pub(crate) fn resident_instance(resident: &ResidentRecord) -> MultiMesh3dInstance {
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(
            Vec3::new(0.72, 1.0, 0.72),
            Quat::IDENTITY,
            resident.position + Vec3::Y * 0.5,
        ),
        color: if resident.tier == TIER_LIVE {
            Vec4::new(1.0, 0.66, 0.22, 1.0)
        } else {
            Vec4::new(0.30, 0.62, 0.86, 0.72)
        },
        ..Default::default()
    }
}

pub fn update_camera(world: &mut World) {
    let handles = *world.resource::<TideportWorld>();
    let requested_preset = world.resource::<TideportSimulation>().camera_preset;
    if let Some(mut camera) = world.get_mut::<TideportCamera>(handles.camera) {
        camera.preset = requested_preset;
    }
    if requested_preset == 4 && world.resource::<TideportSimulation>().lod_focus_bank != 2 {
        crate::sim_lod::reconcile_for_focus(world, 2);
    } else if requested_preset == 1 && world.resource::<TideportSimulation>().lod_focus_bank != 0 {
        crate::sim_lod::reconcile_for_focus(world, 0);
    }
    let state = world.resource::<TideportSimulation>();
    let routes = world.resource::<TransitRoutes>();
    let Some((preset, yaw, pitch)) = world
        .get::<TideportCamera>(handles.camera)
        .map(|camera| (camera.preset, camera.yaw, camera.pitch))
    else {
        return;
    };
    let (position, subject) = match preset {
        2 => (Vec3::new(0.0, 34.0, 51.0), Vec3::new(0.0, 2.0, 0.0)),
        3 => {
            let (position, rotation) = state.train.sample_pose(&routes.train, Vec3::Y);
            let subject = position + Vec3::Y * 1.4;
            (subject - rotation * Vec3::X * 5.0 + Vec3::Y * 2.0, subject)
        }
        4 => {
            let subject = world
                .resource::<ResidentEntities>()
                .entities
                .iter()
                .flatten()
                .find_map(|&entity| {
                    world
                        .get::<Transform3d>(entity)
                        .map(|pose| pose.translation)
                })
                .unwrap_or(Vec3::new(-50.0, 1.0, 0.0));
            (subject - Vec3::new(0.0, -2.8, -6.0), subject + Vec3::Y)
        }
        _ => {
            let orbit = Quat::from_rotation_y(yaw);
            let offset = orbit * Vec3::new(0.0, 88.0 + pitch * 8.0, 112.0);
            (offset, Vec3::ZERO)
        }
    };
    if let Some(pose) = Transform3d::from_translation(position).try_looking_at(subject, Vec3::Y)
        && let Some(mut transform) = world.get_mut::<Transform3d>(handles.camera)
    {
        *transform = pose;
    }
}

pub fn overview_orbit(world: &mut World, direction: f32) {
    let camera = world.resource::<TideportWorld>().camera;
    if let Some(mut pose) = world.get_mut::<TideportCamera>(camera) {
        pose.yaw += direction * 0.08;
    }
}

pub fn overview_tilt(world: &mut World, direction: f32) {
    let camera = world.resource::<TideportWorld>().camera;
    if let Some(mut pose) = world.get_mut::<TideportCamera>(camera) {
        pose.pitch = (pose.pitch + direction * 0.04).clamp(-0.88, 0.35);
    }
}
