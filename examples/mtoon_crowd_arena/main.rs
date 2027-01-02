//! Celestial Parade • native VRM MToon, procedural PCLIP and Afterpose.
#![forbid(unsafe_code)]
mod art;
mod motion;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod terrace;
#[cfg(not(target_arch = "wasm32"))]
mod verify;
#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

use art::Paint;
use motion::Crowd;
use nara::{geometry_gen as geo, prelude::*, render_data_3d::SkinnedMultiMesh3d};
use std::{f32::consts::TAU, sync::Arc};
fn v(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3::new(x, y, z)
}
type DemoResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const SIZE: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    use showcase_cli::Mode;
    let help = "Celestial Parade · MToon 1.0 & Crowd
Usage: mtoon_crowd_arena [--verify [--output-dir DIR] | --bench [--resolution WIDTHxHEIGHT] [--frames N] | --help]
       mtoon_crowd_arena --bench WIDTHxHEIGHT N
Set NARA_CROWD_UNIQUE=1 for shuffled, unshared phases in --bench.
1 / 2 / 3    1,000 / 5,000 / 10,000 heralds
C            Parade / Hero Close-up / Wide Crowd
T / O        Sunlit or Twilight / toggle ink outlines
M / H        Vault to the next mark / hit reaction
Space / F3   Pause / debug HUD";
    let options = showcase_cli::Options {
        benchmark_warmup: Some(verify::BENCH_WARMUP),
        ..Default::default()
    };
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let mode = match args.as_slice() {
        [bench, size, frames]
            if bench == "--bench" && !size.as_encoded_bytes().starts_with(b"-") =>
        {
            showcase_cli::parse_args(
                [
                    bench.clone(),
                    "--resolution".into(),
                    size.clone(),
                    "--frames".into(),
                    frames.clone(),
                ]
                .into_iter(),
                options,
                |_, _| unreachable!(),
            )?
        }
        _ => showcase_cli::parse(help, options, |_, _| unreachable!()),
    };
    match mode {
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Verify { output_dir }) => verify::run(output_dir),
        Some(Mode::Bench { extent, frames }) => verify::bench(extent, frames),
        None => Ok(()),
    }
}
fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Celestial Parade")
            .with_window_size(SIZE.width, SIZE.height)
            .without_gamepad(),
    )?;
    configure(
        &mut app,
        RenderTarget::PrimaryWindow,
        Director::new(0, false, 5000),
    )?;
    app.run()?;
    Ok(())
}

#[derive(Resource)]
struct Director {
    shot: usize,
    night: bool,
    ink: bool,
    count: usize,
    time: f32,
    warp: f32,
    recoil: f32,
    leap: bool,
    kick: bool,
}
impl Director {
    fn new(shot: usize, night: bool, count: usize) -> Self {
        Self {
            shot,
            night,
            count,
            ink: true,
            time: 0.,
            warp: 0.,
            recoil: 0.,
            leap: false,
            kick: false,
        }
    }
    fn view(&self) -> Transform {
        let (eye, focus) = match self.shot {
            0 => (v(-0.65, 1.54, 4.85), v(-0.58, 1.28, 0.)),
            1 => (v(-1.36, 1.16, 4.22), v(-0.23, 1.23, 0.18)),
            _ => (v(0., 65., 66.), v(0., 6., -40.)),
        };
        Transform::from_translation(eye).looking_at(focus, Vec3::Y)
    }
}

#[derive(Resource, UiBindable, Default, PartialEq)]
struct Hud {
    metrics: bool,
    agents: String,
    tiers: String,
    light: String,
    ink: String,
    pose: String,
}

fn configure(app: &mut App, target: RenderTarget, state: Director) -> DemoResult {
    let world = app.world_mut()?;
    world.spawn((
        Camera {
            target,
            projection: CameraProjection::Perspective {
                fov_y: 0.695,
                near: 0.24,
                far: Some(720.),
            },
            clear_color: Some(Color::rgb(0.16, 0.46, 0.88)),
            pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                msaa: MsaaSamples::X4,
                ..Default::default()
            }),
            ..Camera::pbr_3d()
        },
        state.view(),
        HdrSettings::linear(),
    ));
    world.spawn((DirectionalLight::default(), Transform::IDENTITY));
    world.spawn(AmbientLight::default());
    let mat = |p| art::material(p, state.night, state.ink);
    motion::build(world, mat(Paint::Hero)?)?;
    let instances = world.resource_mut::<Crowd>().populate(state.count)?;
    let mut skin = SkinnedMultiMesh3d::new(16)?;
    // Mesh-local reach of the parade clips, including the trailing silk.
    // The renderer checks every pose and expands past the envelope when needed.
    skin.palettes
        .set_animation_bounds(Aabb3d::new(Vec3::splat(-4.), Vec3::splat(4.)))?;
    world.spawn((
        MultiMesh3d::from_mesh(art::knight(false)?, instances),
        skin,
        mat(Paint::Guard)?,
        Transform::IDENTITY,
        Paint::Guard,
    ));
    world.spawn((
        Mesh3d::from_mesh(terrace::build()?),
        mat(Paint::Court)?,
        Transform::IDENTITY,
        Paint::Court,
    ));
    world.spawn((
        Mesh3d::from_mesh(geo::quad(Vec2::new(840., 540.))?),
        mat(Paint::Sky)?,
        Transform::from_xyz(0., -112., -185.),
        Paint::Sky,
        NotShadowCaster,
    ));
    let doc = UiDocument::from_fretb_with_bindings(
        include_bytes!("hud.fretb"),
        "Parade",
        FretHostBindings {
            externs: Hud::FIELDS.iter().map(|f| format!("hud.{f}")).collect(),
            ..Default::default()
        },
    )?;
    let overlay = UiOverlay::new(doc).with_target(target);
    let id = overlay.id();
    world.spawn(overlay);
    app.insert_resource(state)?
        .init_resource::<Hud>()?
        .bind_ui_resource::<Hud>(id, "hud")?
        .add_systems(
            Update,
            (
                controls,
                motion::choreograph,
                lighting,
                motion::parade,
                status,
            )
                .chain(),
        )?;
    Ok(())
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    mut state: ResMut<Director>,
    clock: Res<VirtualTime>,
    mut settings: ResMut<RuntimeTimeSettings>,
) -> SystemResult {
    use KeyCode::*;
    let dt = clock.delta_seconds();
    state.time += dt;
    state.warp = (state.warp - dt).max(0.);
    state.recoil = (state.recoil - dt).max(0.);
    for (key, n) in [(Digit1, 1000), (Digit2, 5000), (Digit3, 10000)] {
        if keys.just_pressed(key) {
            state.count = n;
        }
    }
    if keys.just_pressed(KeyC) {
        state.shot = (state.shot + 1) % 3;
    }
    if keys.just_pressed(KeyT) {
        state.night = !state.night;
    }
    if keys.just_pressed(KeyO) {
        state.ink = !state.ink;
    }
    state.kick |= keys.just_pressed(KeyH);
    state.leap |= keys.just_pressed(KeyM);
    if keys.just_pressed(Space) {
        let paused = settings.time_scale() == 0.;
        settings.set_time_scale(if paused { 1. } else { 0. })?;
    }
    Ok(())
}

fn lighting(
    state: Res<Director>,
    mut previous: Local<Option<(bool, bool)>>,
    mut camera: Single<&mut Transform, (With<Camera>, Without<DirectionalLight>)>,
    mut sun: Single<(&mut Transform, &mut DirectionalLight)>,
    mut fill: Single<&mut AmbientLight>,
    mut materials: Query<(&Paint, &mut StandardMaterial)>,
) -> SystemResult {
    **camera = state.view();
    let previous_state = previous.unwrap_or((false, true));
    let current_state = (state.night, state.ink);
    if *previous == Some(current_state) {
        return Ok(());
    }
    if previous_state != current_state {
        for (&role, mut material) in &mut materials {
            if role == Paint::Sky && previous_state.0 == state.night {
                continue;
            }
            *material = art::material(role, state.night, state.ink).map_err(|e| e.to_string())?;
        }
    }
    *previous = Some(current_state);
    let (pose, light) = &mut *sun;
    let (ray, color, ambient) = if state.night {
        (
            v(-0.8, -0.34, 0.47),
            Color::rgb(0.53, 0.44, 1.),
            Color::rgb(0.15, 0.16, 0.44),
        )
    } else {
        (
            v(0.65, -0.77, -0.48),
            Color::rgb(1., 0.89, 0.75),
            Color::rgb(0.22, 0.265, 0.39),
        )
    };
    pose.rotation = Quat::from_rotation_arc(Vec3::NEG_Z, ray.normalize());
    **light = DirectionalLight {
        color,
        intensity: if state.night { 2.65 } else { 2.19 },
        shadows_enabled: true,
    };
    **fill = AmbientLight {
        color: ambient,
        intensity: 1.,
    };
    Ok(())
}

fn status(
    diagnostics: Res<nara::render_wgpu::RenderDiagnostics>,
    state: Res<Director>,
    crowd: Res<Crowd>,
    mut hud: ResMut<Hud>,
) {
    let [full, mid, far] = crowd.tiers;
    let next = Hud {
        metrics: diagnostics.is_enabled(),
        agents: format!("{},000", state.count / 1000),
        tiers: format!("LOD0  {full}    LOD1  {mid}    LOD2  {far}"),
        light: if state.night { "Twilight" } else { "Sunlit" }.into(),
        ink: if state.ink {
            "Outline ON"
        } else {
            "Outline OFF"
        }
        .into(),
        pose: if state.recoil > 0. {
            "HitReaction"
        } else if state.warp > 0. {
            "MotionWarp"
        } else {
            "IK + Spring"
        }
        .into(),
    };
    if *hud != next {
        *hud = next;
    }
}
