//! Lantern Crossing — a lantern ferry between the shrine and the eastern watch.
mod actors;
mod art;
mod story;
mod valley;

use nara::prelude::*;
type Demo<T = ()> = Result<T, Box<dyn std::error::Error>>;
const SIZE: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());
#[cfg(not(target_arch = "wasm32"))]
#[expect(
    clippy::needless_borrows_for_generic_args,
    clippy::chunks_exact_to_as_chunks,
    reason = "Shared capture helper uses borrowed PNG paths and chunks_exact on Rust 1.100"
)]
#[rustfmt::skip]
#[path = "../common/showcase_capture.rs"]
mod showcase_capture;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
#[cfg(not(target_arch = "wasm32"))]
mod verify;

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Demo {
    use showcase_cli::Mode;
    let help = "Lantern Crossing · HD-2D
Usage: hd2d_frontier [--verify [--output-dir DIR]]
WASD / arrows  Walk    E / Enter  Talk or advance    1 / 2  Choose
F1  Dusk    F2  Noon    F3  Cutaway + debug HUD    Space  Pause ambience
T  Tilt-shift    O  Occluded silhouette    H  Hit flash";
    match showcase_cli::parse(help, Default::default(), |_, _| Ok(())) {
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Verify { output_dir }) => verify::run(output_dir.as_deref()),
        Some(Mode::Bench { extent, frames }) => unreachable!("bench disabled: {extent:?} {frames}"),
        None => Ok(()),
    }
}

fn interactive() -> Demo {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Lantern Crossing").with_window_size(SIZE.width, SIZE.height),
    )?;
    configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.run()?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Shot {
    Dusk,
    Noon,
    Gate,
}

#[derive(Resource)]
struct Journey {
    shot: Shot,
    pos: Vec3,
    facing: Vec3,
    stride: f32,
    flash: f32,
    tilt: bool,
    outline: bool,
}
impl Journey {
    fn at(shot: Shot) -> Self {
        Self {
            shot,
            pos: if shot == Shot::Gate {
                Vec3::new(4.85, 0., -0.3)
            } else {
                Vec3::ZERO
            },
            facing: Vec3::Z,
            stride: 0.,
            flash: 0.,
            tilt: shot != Shot::Noon,
            outline: true,
        }
    }
}

fn configure(app: &mut App, target: RenderTarget) -> Demo {
    app.insert_resource(Journey::at(Shot::Dusk))?
        .insert_resource(ShadowFilterMode::Pcss {
            light_angular_radius: 0.024,
            pcss_penumbra_scale: 1.5,
        })?
        .insert_resource(RenderQualityTier::High)?;
    let world = app.world_mut()?;
    valley::build(world)?;
    let hero = actors::spawn(world)?;
    world.spawn((
        Camera {
            target,
            projection: CameraProjection::Perspective {
                fov_y: 28f32.to_radians(),
                near: 0.1,
                far: Some(100.),
            },
            ..Camera::pbr_3d()
        },
        Transform::default(),
        CameraOcclusionTarget3d::new(hero),
        CameraOcclusionHits3d::default(),
        CameraOcclusionFade3d::default().with_fade_opacity(0.36),
        HdrSettings::aces(),
        Fog3d {
            mode: FogMode3d::Linear {
                start: 24.,
                end: 46.,
            },
            color: Color::rgb(0.32, 0.29, 0.47),
            height_falloff: 0.,
            ..Default::default()
        },
        BloomSettings {
            enabled: true,
            mode: BloomMode::MipChain,
            threshold: 1.05,
            intensity: 0.22,
            soft_knee: 0.4,
            radius: 6.,
        },
        VignetteSettings {
            intensity: 0.32,
            ..Default::default()
        },
        DepthOfFieldSettings {
            focus_band_height: 0.29,
            tilt_angle_radians: 0.16,
            max_blur_px: 7.,
            focal_length_mm: 205.,
            aperture_f_stop: 1.35,
            ..Default::default()
        },
    ));
    world.spawn((DirectionalLight::default(), Transform::default()));
    world.spawn(AmbientLight::default());
    story::mount(world, target)?;
    app.add_systems(
        Update,
        (
            controls,
            story::update,
            actors::animate,
            actors::ambient,
            valley::currents,
            frame_scene,
        )
            .chain(),
    )?;
    Ok(())
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    time: Res<RealTime>,
    mut clock: ResMut<RuntimeTimeSettings>,
    mut j: ResMut<Journey>,
    mut story: ResMut<story::Story>,
) {
    use KeyCode::*;
    for (key, shot) in [(F1, Shot::Dusk), (F2, Shot::Noon), (F3, Shot::Gate)] {
        if keys.just_pressed(key) {
            *j = Journey::at(shot);
            story.close();
        }
    }
    if keys.just_pressed(Space) {
        let scale = if clock.time_scale() == 0. { 1. } else { 0. };
        clock.set_time_scale(scale).expect("valid time scale");
    }
    j.tilt ^= keys.just_pressed(KeyT);
    j.outline ^= keys.just_pressed(KeyO);
    let dt = time.delta_seconds().min(0.08);
    j.flash = if keys.just_pressed(KeyH) {
        1.
    } else {
        (j.flash - 4. * dt).max(0.)
    };
    let held = |a, b| u8::from(keys.pressed(a) || keys.pressed(b)) as f32;
    let dir = Vec3::new(
        held(KeyD, ArrowRight) - held(KeyA, ArrowLeft),
        0.,
        held(KeyS, ArrowDown) - held(KeyW, ArrowUp),
    )
    .normalize_or_zero();
    if dir != Vec3::ZERO && !story.active() {
        j.facing = dir;
        j.stride += dt * 8.;
        let next = j.pos + dir * dt * 3.5;
        j.pos.x = next.x.clamp(-8., 8.);
        j.pos.z = next.z.clamp(-1.04, 1.04);
    } else {
        j.stride = 0.;
    }
}

// Only architectural pieces marked as foreground participate in the custom rig probe.
#[derive(Component)]
struct Foreground;
type GateParts<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static Transform),
    (
        With<Foreground>,
        Without<CameraOcclusionHits3d>,
        Without<DirectionalLight>,
    ),
>;
fn frame_scene(
    j: Res<Journey>,
    story: Res<story::Story>,
    mut camera: Single<
        (
            &mut Transform,
            &mut DepthOfFieldSettings,
            &mut CameraOcclusionHits3d,
        ),
        Without<DirectionalLight>,
    >,
    parts: GateParts,
    mut sun: Single<(&mut DirectionalLight, &mut Transform), Without<CameraOcclusionHits3d>>,
    mut ambient: Single<&mut AmbientLight>,
) {
    let noon = j.shot == Shot::Noon;
    let (lamp, pose) = &mut *sun;
    lamp.color = if noon {
        Color::rgb(1., 0.92, 0.76)
    } else {
        Color::rgb(1., 0.53, 0.32)
    };
    lamp.intensity = if noon { 3.25 } else { 2.35 };
    lamp.shadows_enabled = true;
    **pose =
        Transform::from_xyz(-8., if noon { 14. } else { 6. }, -4.).looking_at(Vec3::ZERO, Vec3::Y);
    ambient.color = if noon {
        Color::rgb(0.72, 0.86, 1.)
    } else {
        Color::rgb(0.41, 0.54, 1.)
    };
    ambient.intensity = if noon { 0.76 } else { 0.54 };
    let (aim, offset) = if story.active() {
        (j.pos + Vec3::Y * 0.22, Vec3::new(0.8, 4., 12.))
    } else if j.shot == Shot::Gate {
        (j.pos + Vec3::Y * 1.1, Vec3::new(0., 4.3, 13.6))
    } else {
        (
            Vec3::new(j.pos.x * 0.42, 0.38, 0.),
            Vec3::new(2.5, 8.55, 22.1),
        )
    };
    let (view, lens, hits) = &mut *camera;
    let eye = aim + offset;
    **view = Transform::from_translation(eye).looking_at(aim, Vec3::Y);
    let chest = j.pos + Vec3::Y * 0.87;
    lens.enabled = j.tilt;
    lens.focus_distance = (eye - chest).dot(offset.normalize());
    lens.focus_band_center_y = 0.5
        - (chest - aim).dot(view.rotation * Vec3::Y)
            / (lens.focus_distance * 2. * 14f32.to_radians().tan());
    hits.0.clear();
    for (e, t) in &parts {
        let f = (t.translation.z - chest.z) / (eye.z - chest.z);
        let delta = (chest.lerp(eye, f) - t.translation).abs();
        if (0.0..1.).contains(&f)
            && delta.x < t.scale.x * 0.5 + 0.38
            && delta.y < t.scale.y * 0.5 + 0.83
        {
            hits.0.push(e);
        }
    }
}
