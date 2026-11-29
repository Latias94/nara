use std::{
    error::Error,
    f32::consts::{PI, TAU},
};

use nara::{
    core::camera::rh::view::look_to_mat4,
    ecs::{DetectChangesMut, With, Without},
    prelude::*,
    render_wgpu::post_process::{Bloom2d, BloomMode, HdrSettings, PostProcess2d, ToneMapping},
    window::WindowId,
};

use crate::simulation::Run;

mod audio;
mod hud;
mod vault;

pub(crate) use audio::verify as verify_audio;

const CAMERA_OFFSET: Vec3 = Vec3::new(1.9, 8.0, 9.9);

#[derive(Component)]
struct SurveyCamera;

pub(crate) fn install(
    app: &mut App,
    target: RenderTarget,
    source: &RuntimeAssetSource,
    audio: bool,
) -> Result<(), Box<dyn Error>> {
    let world = app.world_mut()?;
    let player = world
        .get_resource::<Run>()
        .ok_or("install Relay Vault simulation before its presentation")?
        .actors
        .player;
    let player_transform = world
        .get::<Transform3d>(player)
        .ok_or("Relay Vault player has no transform")?;
    let camera_position = follow_position(player_transform.translation);
    let environment = vault_environment()?;
    world.insert_resource(HdrSettings {
        tone_mapping: ToneMapping::Aces,
        bloom: BloomMode::MipChain,
    });
    world.insert_resource(PostProcess2d {
        bloom: Some(Bloom2d {
            threshold: 1.2,
            intensity: 0.17,
            radius: 5.0,
        }),
        ..Default::default()
    });
    let camera = world
        .spawn((
            Name::new("Vault survey camera"),
            Camera3d {
                target,
                projection: Projection3d::Perspective {
                    fov_y: 46.0_f32.to_radians(),
                    near: 0.2,
                    far: Some(60.0),
                },
                msaa: MsaaSamples::X4,
                ..Default::default()
            },
            Transform3d {
                translation: camera_position,
                rotation: look_rotation(-CAMERA_OFFSET),
                ..Default::default()
            },
            environment,
            SurveyCamera,
        ))
        .id();
    app.add_systems(Update, follow_player)?;
    vault::install(app)?;
    if matches!(
        target,
        RenderTarget::PrimaryWindow | RenderTarget::Window(WindowId::PRIMARY)
    ) {
        hud::install(app)?;
    }
    if audio {
        audio::install(app, source, camera)?;
    }
    Ok(())
}

fn look_rotation(direction: Vec3) -> Quat {
    look_to_mat4(Vec3::ZERO, direction, Vec3::Y)
        .inverse()
        .to_scale_rotation_translation()
        .1
}

fn follow_position(player: Vec3) -> Vec3 {
    // Keep part of the deck in view as the pilot reaches either end of it.
    let focus = Vec3::new(
        player.x * 0.76,
        player.y * 0.42 + 0.25,
        player.z * 0.76 - 0.65,
    );
    focus + CAMERA_OFFSET
}

fn follow_player(
    run: Res<Run>,
    actors: Query<&Transform3d, Without<SurveyCamera>>,
    mut camera: Query<&mut Transform3d, With<SurveyCamera>>,
) {
    if let (Ok(player), Ok(mut camera)) = (actors.get(run.actors.player), camera.single_mut()) {
        let pose = Transform3d {
            translation: follow_position(player.translation),
            ..*camera
        };
        camera.set_if_neq(pose);
    }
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
    EnvironmentMap::equirectangular(WIDTH, HEIGHT, pixels)
}
