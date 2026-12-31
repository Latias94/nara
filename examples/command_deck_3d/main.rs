//! Orbital Drydock Command Deck. Run with --help for capture and timing modes.
mod bay;
mod briefing;
mod flight;
mod markings;
#[cfg(not(target_arch = "wasm32"))]
mod runner;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

use nara::prelude::*;
use std::error::Error;
type DemoResult<T = ()> = Result<T, Box<dyn Error>>;
const DISPLAY: RenderLayers = RenderLayers::layer(1);
const POD_COLUMNS: usize = 200;
const POD_ROWS: usize = 50;
const PODS_PER_SIDE: usize = POD_COLUMNS * POD_ROWS;
const PODS: usize = 2 * PODS_PER_SIDE;
const POD_BATCHES: usize = 4;
const PODS_PER_BATCH: usize = PODS / POD_BATCHES;
const DECAL_COUNT: usize = 512;
const LABELS: [&str; 4] = [
    "CAM 01  /  ORBITAL",
    "CAM 02  /  INTERCEPTOR",
    "CAM 03  /  BAY DECK",
    "CAM 04  /  REACTOR CORE",
];

#[derive(Default, Resource)]
struct Deck {
    solo: Option<usize>,
    heatmap: bool,
    hide_decals: bool,
}
#[derive(Component)]
struct View(usize);
#[derive(Resource, Default, UiBindable, PartialEq)]
struct Hud {
    quad: bool,
    title: String,
    state: String,
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    const HELP: &str = "Usage: command_deck_3d [--verify [--output-dir] DIR | --stress]";
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [] => interactive(),
        [s] if s == "--help" || s == "-h" => {
            println!("{HELP}");
            Ok(())
        }
        [s] if s == "--stress" => runner::stress(),
        [s] if s == "--verify" => runner::verify(None),
        [s, path]
            if s == "--verify"
                && !path.is_empty()
                && !path.as_encoded_bytes().starts_with(b"-") =>
        {
            runner::verify(Some(path.as_ref()))
        }
        [s, flag, path] if s == "--verify" && flag == "--output-dir" && !path.is_empty() => {
            runner::verify(Some(path.as_ref()))
        }
        _ => Err(HELP.into()),
    }
}
fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Orbital Drydock Command Deck").with_window_size(1280, 720),
    )?;
    configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.run()?;
    Ok(())
}

fn configure(app: &mut App, target: RenderTarget) -> DemoResult<RenderImagePacket> {
    let world = app.world_mut()?;
    #[cfg(not(target_arch = "wasm32"))]
    pbr_policy::configure(&mut world.non_send_mut::<nara::render_wgpu::RenderPassRegistry>())?;
    let feed = RenderImagePacket::new(
        RenderImage2d::allocate_handle()?,
        Extent2d::new(480, 270).unwrap(),
    )?;
    world.resource_mut::<RenderImageTargets>().insert(feed);
    bay::build(world, feed)?;
    markings::project(world)?;
    flight::spawn(world)?;
    for (i, fov) in [52_f32, 47., 47., 40., 55.].into_iter().enumerate() {
        let rtt = i == 4;
        let mut cam = world.spawn((
            View(i),
            Name::new(if rtt {
                "CAM 05 / GANTRY FEED"
            } else {
                LABELS[i]
            }),
            Camera {
                render_layers: if rtt || i == 1 {
                    RenderLayers::DEFAULT
                } else {
                    RenderLayers::DEFAULT.union(DISPLAY)
                },
                target: if rtt {
                    RenderTarget::Image(feed.image())
                } else {
                    target
                },
                projection: CameraProjection::Perspective {
                    fov_y: fov.to_radians(),
                    near: 0.1,
                    far: None,
                },

                order: i as i32,
                clear_color: Some(Color::rgb(0.006, 0.012, 0.033)),
                viewport_clear: true,
                ..Camera::pbr_3d()
            },
            HdrSettings::aces(),
            flight::camera(i, 0.),
        ));
        if !rtt {
            cam.insert((
                TaaSettings {
                    enabled: true,
                    blend_factor: 0.86,
                    variance_gamma: 1.25,
                    sharpen_strength: 0.22,
                },
                GtaoSettings {
                    enabled: true,
                    radius: 0.85,
                    intensity: 1.0,
                    ..Default::default()
                },
                BloomSettings {
                    enabled: true,
                    mode: BloomMode::MipChain,
                    threshold: 1.1,
                    soft_knee: 0.15,
                    intensity: 0.19,
                    radius: 6.,
                },
                OutlineSettings3d {
                    width_px: 1.4,
                    ..Default::default()
                },
            ));
        }
    }
    let document = |name| {
        UiDocument::from_fretb_with_bindings(
            include_bytes!("hud.fretb"),
            name,
            FretHostBindings {
                externs: Hud::FIELDS.iter().map(|f| format!("hud.{f}")).collect(),
                ..Default::default()
            },
        )
    };
    world
        .spawn(UiOverlay::new(document("FeedHud")?).with_target(RenderTarget::Image(feed.image())));
    let overlay = UiOverlay::new(document("DeckHud")?).with_target(target);
    let id = overlay.id();
    world.spawn(overlay);
    app.init_resource::<Deck>()?
        .init_resource::<Hud>()?
        .bind_ui_resource::<Hud>(id, "hud")?;
    install_systems(app)?;
    Ok(feed)
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    mut deck: ResMut<Deck>,
    mut clock: ResMut<RuntimeTimeSettings>,
    mut projectors: Query<&mut Visibility, With<Decal3d>>,
) -> SystemResult {
    use KeyCode::*;
    for (i, key) in [Digit1, Digit2, Digit3, Digit4].into_iter().enumerate() {
        if keys.just_pressed(key) {
            deck.solo = Some(i);
        }
    }
    if keys.just_pressed(Digit0) || keys.just_pressed(KeyQ) {
        deck.solo = None;
    }
    if keys.just_pressed(KeyT) {
        deck.heatmap = !deck.heatmap;
    }
    if keys.just_pressed(KeyD) {
        deck.hide_decals = !deck.hide_decals;
        for mut visible in &mut projectors {
            *visible = if deck.hide_decals {
                Visibility::Hidden
            } else {
                Visibility::Inherited
            };
        }
    }
    if keys.just_pressed(Space) {
        let paused = clock.time_scale() == 0.;
        clock.set_time_scale(if paused { 1. } else { 0. })?;
    }
    Ok(())
}

fn views(
    deck: Res<Deck>,
    clock: Res<RuntimeTimeSettings>,
    time: Res<VirtualTime>,
    mut hud: ResMut<Hud>,
    mut cameras: Query<(&View, &mut Camera, &mut Transform)>,
) {
    let quad = deck.solo.is_none();
    for (&View(i), mut cam, mut pose) in &mut cameras {
        if i < 4 {
            let enabled = quad || deck.solo == Some(i);
            let rect = if quad {
                NormalizedViewport::new((i % 2) as f32 * 0.5, (i / 2) as f32 * 0.5, 0.5, 0.5)
            } else {
                None
            };
            if enabled != cam.enabled || rect != cam.normalized_viewport {
                cam.enabled = enabled;
                cam.normalized_viewport = rect;
                cam.reset_history();
            }
        }
        if matches!(i, 1 | 4) {
            *pose = flight::camera(i, time.elapsed_seconds() as f32);
        }
    }
    let state = if clock.time_scale() == 0. {
        "HOLD"
    } else if deck.heatmap {
        "THERMAL"
    } else {
        "LIVE"
    };
    let title = LABELS[deck.solo.unwrap_or(0)];
    if hud.quad != quad || hud.title != title || hud.state != state {
        *hud = Hud {
            quad,
            title: title.into(),
            state: state.into(),
        };
    }
}

fn install_systems(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        Update,
        (
            controls,
            views,
            flight::animate,
            bay::stream,
            briefing::play,
        )
            .chain(),
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn command_deck_3d_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/pbr_policy.rs"]
mod pbr_policy;
