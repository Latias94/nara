use nara::prelude::*;

use crate::{
    DemoResult,
    sim_lod::{RESIDENT_COUNT, ResidentEntities, ResidentRecord, TIER_LIVE},
    simulation::TideportSimulation,
    world::{
        CHANNEL_LEFT, CHANNEL_RIGHT, CREAM, INK, LAND, Model, RED, STEEL, TideportCamera,
        TideportWorld, water_level,
    },
};

#[derive(Resource, Clone)]
pub struct TransitRoutes {
    pub train: Spline3d,
    pub ferry: Spline3d,
}

#[derive(Resource, Clone, Copy, Debug)]
pub struct SceneVisuals {
    pub bridge: [Entity; 2],
    pub signals: [[Entity; 2]; 2],
    pub train: [Entity; 3],
    pub ferry: Entity,
    pub residents: Entity,
}

#[derive(Resource)]
struct SignalLights([StandardMaterial; 3]);

const CAR_SPACING: f32 = 9.2;
const LIFT_ANGLE: f32 = 1.23;

fn leaf(world: &mut World, direction: f32) -> DemoResult<Entity> {
    // Local origin is the trunnion. All deck fittings rotate with it.
    let mut deck = Model::default();
    let center = Vec3::X * (9.0 * direction);
    deck.block(center, Vec3::new(18.0, 0.65, 5.0), INK);
    deck.rails(center, 18.0);
    for z in [-2.4, 2.4] {
        for y in [0.0, 1.65] {
            deck.block(
                center + Vec3::new(0.0, y, z),
                Vec3::new(18.0, 0.32, 0.3),
                RED,
            );
        }
        for i in 0..10 {
            let angle = if i % 2 == 0 { 0.74 } else { -0.74 };
            deck.rotated(
                Vec3::new(direction * (0.9 + 1.8 * i as f32), 0.82, z),
                Vec3::new(2.41, 0.21, 0.22),
                RED,
                Quat::from_rotation_z(direction * angle),
            );
        }
    }
    deck.spawn(
        world,
        if direction > 0.0 {
            "West bascule"
        } else {
            "East bascule"
        },
    )
}

fn towers(world: &mut World) -> DemoResult<[[Entity; 2]; 2]> {
    let mut towers = Model::default();
    let mut signals = [[Entity::PLACEHOLDER; 2]; 2];
    let lens = geometry::sphere(0.64, 12, 8)?;
    for (bank, x) in [CHANNEL_LEFT, CHANNEL_RIGHT].into_iter().enumerate() {
        for (lane, z) in [-3.6, 3.6].into_iter().enumerate() {
            let at = |y| Vec3::new(x + x.signum() * 1.4, y, z);
            towers.block(at(4.9), Vec3::new(1.9, 8.2, 1.9), RED);
            for h in [1.9, 7.8] {
                towers.block(at(h), Vec3::new(2.45, 0.7, 2.45), CREAM);
            }
            towers.block(at(9.3), Vec3::new(3.1, 1.45, 2.6), INK);
            towers.block(at(10.1), Vec3::new(3.2, 0.22, 2.7), STEEL);
            signals[bank][lane] = world
                .spawn((
                    Transform3d::from_translation(at(10.91)),
                    Mesh3d::from_mesh(lens.clone()),
                    StandardMaterial::default(),
                ))
                .id();
        }
    }
    towers.spawn(world, "Counterweight towers")?;
    world.insert_resource(SignalLights(
        [
            Vec3::new(4.0, 0.01, 0.005),
            Vec3::new(4.0, 1.4, 0.01),
            Vec3::new(0.005, 3.3, 0.58),
        ]
        .map(|rgb| StandardMaterial::from_color(Color::rgb(0.04, 0.04, 0.04)).emissive(rgb)),
    ));
    Ok(signals)
}

fn train_car(world: &mut World, engine: bool) -> DemoResult<Entity> {
    let mut car = Model::default();
    car.block(Vec3::Y * 0.56, Vec3::new(8.8, 0.42, 2.95), INK);
    car.block(Vec3::Y * 1.27, Vec3::new(8.66, 1.06, 2.92), RED);
    car.block(Vec3::Y * 2.48, Vec3::new(8.65, 1.38, 2.9), CREAM);
    car.block(
        Vec3::Y * 3.26,
        Vec3::new(8.9, 0.32, 3.08),
        if engine { RED } else { INK },
    );
    car.block(Vec3::Y * 3.53, Vec3::new(6.8, 0.23, 2.5), STEEL);
    for z in [-1.47, 1.47] {
        for x in [-3.25, -1.63, 0.0, 1.63, 3.25] {
            car.window(Vec3::new(x, 2.52, z), Vec3::new(1.13, 0.87, 0.08));
        }
        for x in [-2.9, 2.9] {
            car.block(
                Vec3::new(x, 0.36, z * 0.75),
                Vec3::new(1.68, 0.72, 0.3),
                INK,
            );
        }
    }
    if engine {
        car.block(Vec3::new(4.34, 2.51, 0.0), Vec3::new(0.08, 1.05, 2.5), INK);
        for z in [-1.0, 1.0] {
            car.window(Vec3::new(4.39, 1.38, z), Vec3::new(0.15, 0.44, 0.48));
        }
    }
    car.spawn(
        world,
        if engine {
            "Last train"
        } else {
            "Passenger coach"
        },
    )
}

fn passenger_ferry(world: &mut World) -> DemoResult<Entity> {
    let mut ship = Model::default();
    for (y, h, len, width, color) in [
        (-0.18, 1.9, 15.0, 5.0, RED),
        (1.2, 1.6, 16.2, 5.85, INK),
        (2.11, 0.32, 16.6, 6.22, CREAM),
    ] {
        ship.block(Vec3::Y * y, Vec3::new(len - width, h, width), color);
        for sign in [-1.0, 1.0] {
            ship.round(
                Vec3::new(sign * (len - width) * 0.5, y, 0.0),
                Vec3::new(width, h, width),
                color,
            );
        }
    }
    ship.block(Vec3::Y * 3.4, Vec3::new(10.4, 2.3, 4.92), Vec3::ONE);
    ship.block(Vec3::Y * 4.62, Vec3::new(11.2, 0.34, 5.44), RED);
    ship.block(
        Vec3::new(2.6, 5.59, 0.0),
        Vec3::new(3.8, 1.7, 4.1),
        Vec3::ONE,
    );
    ship.block(Vec3::new(4.52, 5.75, 0.0), Vec3::new(0.1, 0.88, 3.82), INK);
    ship.block(Vec3::new(2.6, 6.5, 0.0), Vec3::new(4.4, 0.23, 4.6), INK);
    for sign in [-1.0, 1.0] {
        for i in -2..=2 {
            ship.window(
                Vec3::new(i as f32 * 1.8, 3.49, sign * 2.48),
                Vec3::new(1.35, 1.0, 0.12),
            );
        }
        ship.window(Vec3::new(5.22, 3.5, sign * 1.2), Vec3::new(0.15, 1.0, 1.7));
        ship.block(
            Vec3::new(2.7, 5.75, sign * 2.08),
            Vec3::new(3.25, 0.88, 0.12),
            INK,
        );
    }
    ship.round(Vec3::new(2.6, 8.0, 0.0), Vec3::new(0.13, 3.2, 0.13), CREAM);
    ship.block(Vec3::new(2.6, 9.1, 0.0), Vec3::new(0.17, 0.14, 2.85), INK);
    ship.window(Vec3::new(2.6, 9.7, 0.0), Vec3::splat(0.34));
    for sign in [-1.0, 1.0] {
        for x in [-4.0, -2.0, 0.0, 2.0, 4.0] {
            ship.window(Vec3::new(x, 1.28, sign * 2.94), Vec3::new(0.44, 0.39, 0.09));
        }
        ship.block(
            Vec3::new(6.45, 2.76, sign * 0.94),
            Vec3::new(0.12, 0.14, 1.9),
            CREAM,
        );
        for z in [0.85, 1.8] {
            ship.block(
                Vec3::new(6.45, 2.5, sign * z),
                Vec3::new(0.12, 0.5, 0.12),
                CREAM,
            );
        }
    }
    for (h, color) in [
        (5.25, INK),
        (6.25, RED),
        (7.25, CREAM),
        (8.25, RED),
        (9.25, INK),
    ] {
        ship.round(Vec3::new(-2.1, h, 0.0), Vec3::new(1.94, 1.0, 1.94), color);
    }
    ship.spawn(world, "Passenger ferry")
}

pub fn install_routes(world: &mut World) -> DemoResult {
    let train = Spline3d::try_catmull_rom(
        [Vec3::new(-76.0, 2.45, 0.0), Vec3::new(76.0, 2.45, 0.0)],
        CatmullRomKind::Chordal,
        false,
    )?;
    let ferry = Spline3d::try_catmull_rom(
        [Vec3::new(0.0, 0.0, -62.0), Vec3::new(0.0, 0.0, 62.0)],
        CatmullRomKind::Chordal,
        false,
    )?;
    world.insert_resource(TransitRoutes { train, ferry });
    // Leave enough approach track for both coaches at time zero.
    world.resource_mut::<TideportSimulation>().train.distance = 2.0 * CAR_SPACING;
    Ok(())
}

pub fn spawn(world: &mut World, _: &TideportWorld) -> DemoResult {
    install_routes(world)?;
    let bridge = [leaf(world, 1.0)?, leaf(world, -1.0)?];
    let signals = towers(world)?;
    let train = [
        train_car(world, true)?,
        train_car(world, false)?,
        train_car(world, false)?,
    ];
    let ferry = passenger_ferry(world)?;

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
        signals,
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
        let train_poses = [0.0, CAR_SPACING, 2.0 * CAR_SPACING].map(|offset| {
            state
                .train
                .with_distance(state.train.distance.max(2.0 * CAR_SPACING) - offset)
                .sample_pose(&routes.train, Vec3::Y)
        });
        let ferry_pose = state.ferry.sample_pose(&routes.ferry, Vec3::Y);
        let angle = state.bridge.progress() * LIFT_ANGLE;
        for (entity, x) in handles
            .bridge
            .into_iter()
            .zip([CHANNEL_LEFT, CHANNEL_RIGHT])
        {
            if let Some(mut bridge) = world.get_mut::<Transform3d>(entity) {
                bridge.rotation = Quat::from_rotation_z(-x.signum() * angle);
                bridge.translation = Vec3::new(x, 1.8, 0.0);
            }
        }
        // The rear pair faces rail traffic, the front pair faces the channel.
        let aspects = match state.grant() {
            CorridorGrant::LaneA => [2, 0],
            CorridorGrant::LaneB => [0, 2],
            CorridorGrant::Transitioning => [1, 1],
        };
        for pair in handles.signals {
            for (entity, aspect) in pair.into_iter().zip(aspects) {
                let light = world.resource::<SignalLights>().0[aspect].clone();
                if let Some(mut lens) = world.get_mut::<StandardMaterial>(entity)
                    && *lens != light
                {
                    *lens = light;
                }
            }
        }
        for (entity, (translation, rotation)) in handles.train.into_iter().zip(train_poses) {
            if let Some(mut train) = world.get_mut::<Transform3d>(entity) {
                train.translation = translation;
                train.rotation = rotation;
            }
        }
        if let Some(mut ferry) = world.get_mut::<Transform3d>(handles.ferry) {
            let wave_phase = state.sim_seconds * (1.0 + state.tide_height * 0.35);
            ferry.translation = ferry_pose.0
                + Vec3::Y
                    * (water_level(state.tide_height)
                        + (0.14 + 0.20 * state.tide_height) * wave_phase.sin());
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
            resident.position + Vec3::Y * (LAND + 0.5),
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
        2 => (Vec3::new(14.0, 21.0, 48.0), Vec3::new(-6.0, 6.0, 0.0)),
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
            (offset + Vec3::Y * 7.0, Vec3::Y * 7.0)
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
