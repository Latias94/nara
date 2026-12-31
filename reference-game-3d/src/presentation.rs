use std::f32::consts::{PI, TAU};

use nara::{
    core::camera::rh::view::look_to_mat4,
    ecs::{bevy_ecs::schedule::common_conditions::on_message, schedule::IntoScheduleConfigs},
    prelude::*,
    render_core::ViewPipelineId,
    render_wgpu::{
        RenderPassRegistry,
        post_process::{BloomMode, BloomSettings, HdrSettings},
    },
    render3d::{Fog3d, FogMode3d, Gpu3dPass, GtaoSettings, SsrSettings},
};

use crate::{
    GameResult,
    simulation::{AdvanceRun, GATE_CENTER, Run, RunRestarted},
};

mod audio;
pub(crate) mod hud;
mod music;
#[cfg(test)]
pub(crate) use music::MIX;
mod outline;
mod quality;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use quality::GateFog;
mod vault;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use audio::verify as verify_audio;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use outline::ObjectiveMask;
pub(crate) use outline::OutlineGeometry;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use vault::PulseSparks;

const CAMERA_OFFSET: Vec3 = Vec3::new(1.9, 8.0, 9.9);
const CAMERA_PIVOT: Vec3 = Vec3::new(0.0, 0.15, 0.0);
const BLOOM_INTENSITY: f32 = 0.17;
pub(crate) const TERMINAL_POSITION: Vec3 = Vec3::new(2.53, 1.76, GATE_CENTER.z + 0.23);
const TERMINAL_SIZE: Vec2 = Vec2::new(1.52, 0.76);

pub(crate) fn install(app: &mut App, target: RenderTarget, audio: bool) -> GameResult<()> {
    // Skin the small pilot rig in the vertex shader. Compute pre-skinning
    // creates two bind groups per primitive every frame for this six-part rig.
    app.world_mut()?
        .get_non_send_mut::<RenderPassRegistry>()
        .ok_or("Relay Vault needs the 3D render pass registry")?
        .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
        .ok_or("Relay Vault needs the stock 3D view pass")?
        .set_pre_skin_enabled(false);
    let camera = install_camera(app, target)?;
    vault::install(app)?;
    hud::install(app, target)?;
    outline::install(app, camera, target)?;
    if audio {
        audio::install(app, camera)?;
        crate::pilot::install_footstep_audio(app)?;
    }
    Ok(())
}

pub(crate) fn install_camera(app: &mut App, target: RenderTarget) -> GameResult<Entity> {
    let world = app.world_mut()?;
    let player = world
        .get_resource::<Run>()
        .ok_or("install Relay Vault simulation before its presentation")?
        .actors
        .player;
    let player_transform = world
        .get::<Transform>(player)
        .ok_or("Relay Vault player has no transform")?;
    let camera_position = player_transform.translation + CAMERA_PIVOT + CAMERA_OFFSET;
    let mut arm = SpringArm3d::new(CAMERA_OFFSET);
    // Keep the sweep origin inside the player capsule even when rounding a wall or gate.
    arm.pivot_offset = CAMERA_PIVOT;
    arm.follow_damping = 0.0;
    arm.collision = Some(SpringArmSweep3d {
        padding: 0.02,
        ..Default::default()
    });
    let environment = vault_environment()?;
    let camera = world
        .spawn((
            Name::new("Vault survey camera"),
            HdrSettings::aces(),
            BloomSettings {
                enabled: true,
                soft_knee: 0.0,
                threshold: 1.2,
                intensity: BLOOM_INTENSITY,
                radius: 5.0,
                mode: BloomMode::MipChain,
            },
            SsrSettings {
                enabled: false,
                max_distance: 12.0,
                max_steps: 32,
                intensity: 0.3,
                ..Default::default()
            },
            Camera {
                target,
                projection: CameraProjection::Perspective {
                    fov_y: 46.0_f32.to_radians(),
                    near: 0.2,
                    far: Some(60.0),
                },
                pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                }),
                ..Camera::pbr_3d()
            },
            Transform {
                translation: camera_position,
                rotation: look_rotation(-CAMERA_OFFSET),
                ..Default::default()
            },
            arm,
            CameraFollowTarget(player),
            RayPick3d {
                max_distance: 60.0,
                ..Default::default()
            },
            GtaoSettings {
                enabled: true,
                radius: 0.85,
                intensity: 0.60,
                ..Default::default()
            },
            Fog3d {
                mode: FogMode3d::Exponential { density: 0.042 },
                color: Color::rgb(0.078, 0.12, 0.18),
                base_height: 0.25,
                height_falloff: 0.23,
                ..Default::default()
            },
            VolumetricFog3d {
                enabled: true,
                base_density: 0.006,
                albedo: LinearRgb::new(0.42, 0.62, 0.85),
                ambient_inscatter: LinearRgb::new(0.015, 0.025, 0.045),
                anisotropy: 0.45,
                max_distance: 28.0,
                height_falloff: 0.25,
                temporal_blend: 0.85,
                ..Default::default()
            },
            environment,
        ))
        .id();
    install_camera_reset(app, camera)?;
    quality::install(app, camera)?;
    Ok(camera)
}

fn install_camera_reset(app: &mut App, camera: Entity) -> GameResult<()> {
    app.add_systems(
        FixedUpdate,
        (move |mut arms: Query<&mut SpringArmState3d>| {
            if let Ok(mut arm) = arms.get_mut(camera) {
                arm.reset();
            }
        })
        .in_set(FixedUpdateSet::Prepare)
        .after(AdvanceRun)
        .run_if(on_message::<RunRestarted>),
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn relay_vault_schedules_are_unambiguous() -> GameResult<()> {
    use nara::ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};

    // Install the same gameplay and presentation systems as the windowed game.
    let mut app = App::new();
    crate::simulation::install_systems(&mut app)?;
    crate::drone::install_patrol(&mut app)?;
    crate::security_door::install_systems(&mut app)?;
    app.set_schedule_build_settings(
        FixedUpdate,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )?;
    crate::pilot::install_animation_tick(&mut app)?;
    let camera = app.world_mut()?.spawn_empty().id();
    install_camera_reset(&mut app, camera)?;
    quality::install(&mut app, camera)?;
    vault::install_systems(&mut app)?;
    hud::install_systems(&mut app)?;
    outline::install_systems(&mut app)?;
    audio::install_systems(&mut app)?;
    crate::pilot::install_footstep_system(&mut app)?;
    for stage in [FixedUpdate, Update, PostUpdate, RenderExtract] {
        let report = app.inspect_schedule(stage)?;
        assert!(!report.systems.is_empty());
        assert!(report.ambiguities.is_empty(), "{:?}", report.ambiguities);
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
    Ok(())
}

pub(crate) fn look_rotation(direction: Vec3) -> Quat {
    look_to_mat4(Vec3::ZERO, direction, Vec3::Y)
        .inverse()
        .to_scale_rotation_translation()
        .1
}

fn vault_environment() -> Result<EnvironmentMap, nara::render3d::EnvironmentMapError> {
    const WIDTH: u32 = 128;
    const HEIGHT: u32 = WIDTH / 2;
    let horizon = Vec3::new(0.055, 0.09, 0.15);
    let zenith = Vec3::new(0.14, 0.25, 0.38);
    let ground = Vec3::new(0.012, 0.017, 0.023);
    let skylight = Vec3::new(-0.55, 0.76, -0.34).normalize();
    let service_light = Vec3::new(0.40, 0.33, 0.84).normalize();
    let mut pixels = Vec::with_capacity((WIDTH * HEIGHT) as usize);
    for y in 0..HEIGHT {
        let (radial, up) = (PI * (y as f32 + 0.5) / HEIGHT as f32).sin_cos();
        let sky = horizon.lerp(if up >= 0.0 { zenith } else { ground }, up.abs());
        for x in 0..WIDTH {
            let longitude = TAU * ((x as f32 + 0.5) / WIDTH as f32 - 0.5);
            let (sin, cos) = longitude.sin_cos();
            let direction = Vec3::new(radial * cos, up, radial * sin);
            let cool = Vec3::new(2.5, 3.5, 5.0) * direction.dot(skylight).max(0.0).powi(24);
            let warm = Vec3::new(1.8, 0.72, 0.22) * direction.dot(service_light).max(0.0).powi(36);
            pixels.push((sky + cool + warm).to_array());
        }
    }
    // The renderer bakes this immutable panorama to irradiance and prefiltered reflections.
    EnvironmentMap::try_equirectangular(WIDTH, HEIGHT, pixels)
}
