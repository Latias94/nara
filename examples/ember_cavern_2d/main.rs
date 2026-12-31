#![forbid(unsafe_code)]

//! A lantern, a sealed vault, and an ember that can turn back time.
mod art;
mod cavern;
mod gameplay;
#[cfg(not(target_arch = "wasm32"))]
mod runner;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_capture.rs"]
mod showcase_capture;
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

type DemoResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};
const AMBER: Color = Color::rgb(1., 0.25, 0.037);
const CYAN: Color = Color::rgb(0.029, 0.84, 1.);
const VIOLET: Color = Color::rgb(0.40, 0.12, 1.);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Preset {
    #[default]
    Sanctuary,
    Threshold,
    Relief,
    Crucible,
}

impl Preset {
    fn framing(self) -> (Vec2, f32) {
        match self {
            Self::Sanctuary => (Vec2::ZERO, 1.),
            Self::Threshold => (Vec2::new(382., -59.), 1.85),
            Self::Relief => (Vec2::new(142., -95.), 1.88),
            Self::Crucible => (Vec2::new(-339., -109.), 1.84),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Sanctuary => "Sanctuary",
            Self::Threshold => "Crystal vault",
            Self::Relief => "Carved stele",
            Self::Crucible => "Crucible",
        }
    }

    fn apply(self, camera: &mut Camera, transform: &mut Transform) {
        let (center, zoom) = self.framing();
        if let CameraProjection::Orthographic { zoom: current, .. } = &mut camera.projection {
            *current = zoom;
        }
        transform.set_xy(center);
    }
}

#[derive(Resource, UiBindable, Default)]
struct Hud {
    view: String,
    objective: String,
    lighting: String,
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    const HELP: &str = "Usage: ember_cavern_2d [--verify [--output-dir DIR]]

        A/D or Left/Right  Move     W/Up  Jump
        Aim with the pointer        Space/E/Left click  Throw ember
        R  Rewind     G  GI     P  Pixel lock     1–4  Views     F3  Debug HUD";
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => interactive().map_err(|error| -> Box<dyn Error> { error }),
        [help] if help == "--help" || help == "-h" => {
            println!("{HELP}");
            Ok(())
        }
        [verify] if verify == "--verify" => runner::verify(None),
        [verify, flag, dir]
            if verify == "--verify" && flag == "--output-dir" && !dir.is_empty() =>
        {
            runner::verify(Some(dir.as_ref()))
        }
        _ => Err(HELP.into()),
    }
}

fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Ember Cavern 2D").with_window_size(EXTENT.width, EXTENT.height),
    )?;
    configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.run()?;
    Ok(())
}

fn configure(app: &mut App, target: RenderTarget) -> DemoResult<Entity> {
    app.add_plugins((SplineTerrain2dPlugin, Water2dPlugin))?;
    app.insert_resource(nara::physics2d::Physics2dConfig::with_pixels_per_meter(
        48.,
    )?)?;
    let world = app.world_mut()?;
    let art = art::Art::new(world)?;
    cavern::build(world, &art)?;
    gameplay::build(world, &art)?;
    let camera = world
        .spawn((
            Camera::flat_2d()
                .with_target(target)
                .with_clear_color(Color::from_hex(0x100f1b)),
            Transform::IDENTITY,
            Lighting2d {
                ambient: Color::rgb(0.16, 0.15, 0.20),
            },
            LightingRaster2d::default(),
            Gi2dSettings {
                enabled: true,
                cascade_count: 6,
                intensity: 1.05,
                max_radiance: 9.,
                use_normal_direction: true,
                ..Default::default()
            },
            HdrSettings::linear(),
            BloomSettings {
                threshold: 0.89,
                soft_knee: 0.26,
                intensity: 0.23,
                radius: 5.,
                ..BloomSettings::hdr()
            },
            VignetteSettings {
                intensity: 0.23,
                smoothness: 0.72,
                ..Default::default()
            },
        ))
        .id();
    let doc = UiDocument::from_fretb_with_bindings(
        include_bytes!("hud.fretb"),
        "CavernHud",
        FretHostBindings {
            externs: Hud::FIELDS.iter().map(|f| format!("hud.{f}")).collect(),
            ..Default::default()
        },
    )?;
    let overlay = UiOverlay::new(doc).with_target(target);
    let id = overlay.id();
    world.spawn(overlay);
    app.init_resource::<Hud>()?
        .bind_ui_resource::<Hud>(id, "hud")?;
    app.add_systems(
        PostUpdate,
        cavern::skin_terrain.after(SpatialSet::SpatialPropagateInitial),
    )?
    .add_systems(
        FixedUpdate,
        gameplay::fixed_embers
            .in_set(FixedUpdateSet::Simulate)
            .before(Physics2dSet::Step),
    )?
    .add_systems(
        FixedUpdate,
        (gameplay::move_explorer, gameplay::splash_spring)
            .chain()
            .before(Water2dSet)
            .in_set(FixedUpdateSet::Simulate)
            .after(Physics2dSet::Step),
    )?
    .add_systems(PreUpdate, controls)?
    .add_systems(Update, (cavern::animate, gameplay::draw, hud).chain())?;
    Ok(camera)
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    pointer: Res<PointerState>,
    mapping: WorldPointer,
    mut game: ResMut<gameplay::Game>,
    mut view: Single<(
        Entity,
        &mut Camera,
        &mut Transform,
        &mut Gi2dSettings,
        &mut LightingRaster2d,
    )>,
) {
    let (entity, camera, transform, gi, raster) = &mut *view;
    for (key, preset) in [
        (KeyCode::Digit1, Preset::Sanctuary),
        (KeyCode::Digit2, Preset::Threshold),
        (KeyCode::Digit3, Preset::Relief),
        (KeyCode::Digit4, Preset::Crucible),
    ] {
        if keys.just_pressed(key) {
            game.preset = preset;
            preset.apply(camera, transform);
        }
    }
    if keys.just_pressed(KeyCode::KeyG) {
        gi.enabled = !gi.enabled;
    }
    if keys.just_pressed(KeyCode::KeyP) {
        raster.snap = match raster.snap {
            LightingSnap2d::Continuous => LightingSnap2d::WorldTexel {
                size: 3.,
                origin: Vec2::ZERO,
            },
            LightingSnap2d::WorldTexel { .. } => LightingSnap2d::Continuous,
        };
    }
    game.aim = pointer
        .position()
        .and_then(|point| mapping.window_to_world(*entity, point));
}

fn hud(
    game: Res<gameplay::Game>,
    wall: Res<cavern::Wall>,
    view: Single<(&Gi2dSettings, &LightingRaster2d)>,
    mut hud: ResMut<Hud>,
) {
    let (gi, raster) = *view;
    let objective = if game.restored {
        "Sanctuary rekindled · R to replay"
    } else if !game.has_relic {
        "Recover the star above the shrine"
    } else if !wall.is_open() {
        "Blast a passage into the vault"
    } else {
        "Carry the star to the vault portal"
    };
    let mode = match (gi.enabled, raster.snap) {
        (true, LightingSnap2d::Continuous) => "G  GI on    ·    P  Smooth    ·    1–4  Views",
        (false, LightingSnap2d::Continuous) => "G  GI off   ·    P  Smooth    ·    1–4  Views",
        (true, _) => "G  GI on    ·    P  Texel lock    ·    1–4  Views",
        (false, _) => "G  GI off   ·    P  Texel lock    ·    1–4  Views",
    };
    if hud.view != game.preset.label() {
        hud.view = game.preset.label().into();
    }
    if hud.objective != objective {
        hud.objective = objective.into();
    }
    if hud.lighting != mode {
        hud.lighting = mode.into();
    }
}
