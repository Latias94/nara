//! A flooded festival courtyard lit by a flock of paper lanterns.
#[cfg(feature = "audio")]
mod music;
mod scene;
use nara::prelude::*;
type DemoResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    const HELP: &str = "Usage: lantern_citadel_3d [--verify [--output-dir] DIR]";
    match args.as_slice() {
        [] => interactive(),
        [s] if s == "--help" || s == "-h" => {
            println!("{HELP}");
            Ok(())
        }
        [s, dir]
            if s == "--verify" && !dir.is_empty() && !dir.as_encoded_bytes().starts_with(b"-") =>
        {
            verify(dir.as_ref())
        }
        [s, flag, dir] if s == "--verify" && flag == "--output-dir" && !dir.is_empty() => {
            verify(dir.as_ref())
        }
        _ => Err(HELP.into()),
    }
}

fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Lantern Citadel 3D")
            .with_window_size(EXTENT.width, EXTENT.height),
    )?;
    configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.run()?;
    Ok(())
}

const PCSS: ShadowFilterMode = ShadowFilterMode::Pcss {
    light_angular_radius: 0.018,
    pcss_penumbra_scale: 1.7,
};
const OIT: TransparencyMode = TransparencyMode::WeightedBlendedOit;

#[derive(Resource, Default)]
struct Director {
    shot: usize,
    time: f32,
    paused: bool,
}
#[derive(Component)]
struct MainView;

fn configure(app: &mut App, target: RenderTarget) -> DemoResult {
    app.init_resource::<Director>()?
        .insert_resource(OIT)?
        .insert_resource(PCSS)?
        .insert_resource(RenderQualityTier::High)?;
    install_systems(app)?;
    let world = app.world_mut()?;
    world.spawn((
        MainView,
        Camera3d {
            target,
            projection: Projection3d::Perspective {
                fov_y: 42f32.to_radians(),
                near: 0.1,
                far: None,
            },
            msaa: MsaaSamples::Off,
            clear_color: Some(Color::rgb(0.012, 0.018, 0.075)),
            ..Default::default()
        },
        Transform3d::default(),
        HdrSettings::aces(),
        BloomSettings {
            enabled: true,
            mode: BloomMode::MipChain,
            threshold: 1.05,
            intensity: 0.19,
            soft_knee: 0.3,
            radius: 6.,
        },
        VignetteSettings {
            intensity: 0.23,
            ..Default::default()
        },
    ));
    scene::build(world)?;
    #[cfg(feature = "audio")]
    if target == RenderTarget::PrimaryWindow {
        music::install(app)?;
    }
    Ok(())
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    mut director: ResMut<Director>,
    mut mode: ResMut<TransparencyMode>,
    mut filter: ResMut<ShadowFilterMode>,
) {
    use KeyCode::*;
    for (shot, key) in [Digit1, Digit2, Digit3].into_iter().enumerate() {
        if keys.just_pressed(key) {
            director.shot = shot;
        }
    }
    if keys.just_pressed(Space) {
        director.paused = !director.paused;
    }
    if keys.just_pressed(KeyO) {
        *mode = if *mode == OIT {
            TransparencyMode::Sorted
        } else {
            OIT
        };
    }
    if keys.just_pressed(KeyS) {
        *filter = if *filter == PCSS {
            ShadowFilterMode::Pcf
        } else {
            PCSS
        };
    }
}

fn camera(
    clock: Res<VirtualTime>,
    mut director: ResMut<Director>,
    mut camera: Single<&mut Transform3d, With<MainView>>,
) {
    if !director.paused {
        director.time += clock.delta_seconds();
    }
    let (eye, aim) = match director.shot {
        0 => (Vec3::new(1.3, 4.3, 21.), Vec3::new(0., 3.75, 0.)),
        1 => (Vec3::new(3.65, 2.2, 8.5), Vec3::new(0.3, 2., 2.)),
        _ => (Vec3::new(-10., 13., 11.), Vec3::new(0., 3., 0.)),
    };
    let orbit = Quat::from_rotation_y(0.17 * (director.time * 0.22).sin());
    **camera = Transform3d::from_translation(orbit * eye).looking_at(aim, Vec3::Y);
}

#[cfg(not(target_arch = "wasm32"))]
fn verify(dir: &std::path::Path) -> DemoResult {
    use nara::render_wgpu::{OffscreenRunner, TextureCache, write_rgba8_png};
    std::fs::create_dir_all(dir)?;
    let (gpu, mut config) = showcase_verify::request_offscreen()?;
    println!("adapter={}", gpu.adapter().get_info().name);
    config.warmup_frames = 8;
    config.assert_zero_steady_allocations = true;
    let mut sorted = Vec::new();
    // Start each shot from identical water phase, light positions and render history.
    for (name, shot, mode) in [
        ("oit", 0, OIT),
        ("sorted", 1, TransparencyMode::Sorted),
        ("glass_oit", 1, OIT),
    ] {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen())?;
        let mut builder = OffscreenRunner::builder(gpu.clone(), app, EXTENT, config)?;
        let target = RenderTarget::Image(builder.primary_image().image());
        configure(builder.app_mut(), target)?;
        builder
            .app_mut()
            .insert_resource(Director {
                shot,
                paused: shot == 1,
                time: 0.,
            })?
            .insert_resource(mode)?;
        let mut runner = builder.start()?;
        runner.renderer_mut().set_idle_texture_budget_bytes(
            TextureCache::DEFAULT_IDLE_BUDGET_BYTES.max(192 * 1024 * 1024),
        );
        let frame = runner.step_frames(config.warmup_frames + 4, FixedTime::DEFAULT_TIMESTEP)?;
        let world = runner.runtime().world();
        let lights = world
            .try_query::<&PointLight>()
            .unwrap()
            .iter(world)
            .count();
        assert_eq!(lights, 128);
        let reflection = world
            .try_query::<&WaterPlanarReflectionRig3d>()
            .unwrap()
            .iter(world)
            .next()
            .unwrap()
            .target
            .image();
        assert!(
            frame
                .images
                .iter()
                .any(|(packet, _)| packet.image() == reflection)
        );
        assert_eq!(*world.resource::<TransparencyMode>(), mode);
        assert_eq!(*world.resource::<ShadowFilterMode>(), PCSS);
        let pixels = runner.readback_primary(&frame)?;
        write_rgba8_png(
            dir.join(format!("lantern_citadel_{name}.png")),
            EXTENT.width,
            EXTENT.height,
            &pixels,
        )?;
        let work = frame.report.work;
        println!(
            "{name} lights={lights} mode={mode:?} shadow=PCSS steady_frames=4 created_buffers={} created_textures={}",
            work.created_buffer_calls, work.created_texture_calls
        );
        if shot == 1 {
            if mode == TransparencyMode::Sorted {
                sorted = pixels;
            } else {
                assert_eq!(pixels.len(), sorted.len());
                let error: u64 = pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(sorted.as_chunks::<4>().0)
                    .map(|(a, b)| (0..3).map(|i| u64::from(a[i].abs_diff(b[i]))).sum::<u64>())
                    .sum();
                let mae = error as f64 / (pixels.len() / 4 * 3) as f64;
                println!("crossing_rgb_mae={mae:.6}");
                assert!(mae > 0.);
            }
        }
        runner.finish()?;
    }
    Ok(())
}

fn install_systems(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        Update,
        (controls, camera, scene::drift, scene::ribbons).chain(),
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn lantern_citadel_3d_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app).unwrap();
    #[cfg(feature = "audio")]
    music::install_controls(&mut app).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
