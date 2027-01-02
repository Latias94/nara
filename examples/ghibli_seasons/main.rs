//! *The Mill of Four Winds* (`《纸灯溪》`) — Nara flagship Stylized PBR × Ghibli 4-season showcase.
//!
//! Uses continuous `EnvironmentFrame3d`,
//! per-light `ShaderMaterial3d` hooks (`direct_light_custom` / `indirect_light_custom` / `surface_override`
//! / `vertex_displace`), typed `MaterialParameters`, `FullPbr` custom transmission, 8-layer
//! height-blended `TerrainMaterialSet3d`, `SurfaceAccumulation3d`, `River3d` + `HydrologyField3d`,
//! automatic single-submission HDR `WaterPlanarReflectionRig3d`, GPU-driven indirect LOD
//! `MultiMesh3d` trees with phenology, `FoliageField3d`, `GpuParticleEmitter3d` 3D mesh particles,
//! `CloudWeatherMap3d` + `HeroCloudVolume3d` + live Cloud IBL, responsive `DdgiVolume3d` +
//! `GiDirtyRegion3d` + `GiEmissiveProxy3d`, `PainterlySettings3d`, `InkCreaseSettings3d`,
//! pre-resident 4-season dual-LUT `ColorGradingSettings`, `LensTrack`, and transactional
//! `UiLivePreviewMode::Live` Fret HUD.
//!
//! Run `cargo run --locked --example ghibli_seasons --no-default-features --features dev-3d -- --help`
//! for controls, verification, full visual matrix capture, and benchmarking.

mod architecture;
mod atmosphere;
mod cameras;
mod ecosystem;
#[cfg(not(target_arch = "wasm32"))]
mod experiment;
mod hud;
mod materials;
#[path = "../common/showcase_render_modes.rs"]
mod render_modes;
#[cfg(not(target_arch = "wasm32"))]
mod runner;
// Keep the shared Wave 21D contracts read-only in this track.
#[allow(clippy::unnecessary_cast)]
mod seasons;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod terrain_river;
#[allow(clippy::needless_bool)]
mod world_layout;

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

use nara::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use showcase_cli::{Mode, Options};

use crate::{
    seasons::{SeasonClimate, SeasonController, SeasonId, TimeOfDay},
    world_layout::{BASIN_WATER_Y, CameraShotKind},
};

pub type DemoResult<T> = Result<T, Box<dyn Error>>;

const MEADOW_LAYER: RenderLayers = RenderLayers::layer(3);

#[cfg(not(target_arch = "wasm32"))]
const HELP: &str = "The Mill of Four Winds (纸灯溪) | Stylized PBR x Ghibli 4-Season Showcase

Usage:
  ghibli_seasons [--season spring|summer|autumn|winter]
                 [--time noon|golden|blue_hour|moonlight]
                 [--shot panorama|creek_walk|closeup|witness|orbit]
                 [--quality low|medium|high|ultra] [--lite]
                 [--skip LIST] [--raw-pbr] [--dyn-res] [--target-fps N]
  ghibli_seasons --verify [--output-dir DIR | --out-dir DIR] [--json-report FILE]
  ghibli_seasons --full-matrix [--output-dir DIR]
  ghibli_seasons --bench [--frames N] [--resolution WxH]
                 [--season SEASON] [--time TIME] [--shot SHOT]
                 [--quality TIER] [--lite] [--skip LIST] [--raw-pbr]
                 [--dyn-res] [--target-fps N] [--ab-disable LIST] [--json-report FILE]
  ghibli_seasons --help

--reflection-every-frame disables the two-frame reflection cadence for A/B runs.
--bench reports offscreen GPU-equivalent throughput from median GPU timestamps.
--bench and --verify accept --json-report FILE and repeatable --ab-disable LIST.
  Choose clouds,water,reflection,shadows,tree-shadows,post. Use reflection to keep
  water surfaces or water to remove surfaces and reflections while retaining
  hydrology. Use tree-shadows to disable only tree casters. Post disables TAA,
  bloom, DoF, grading, painterly and ink.
  For A/B runs keep the adapter, backend, quality, resolution, shot and frame
  count fixed. Leave dynamic resolution off. Intervals include the GPU wait.
--dyn-res adapts the benchmark image or interactive planar reflection to frame time.
--target-fps N sets its target (default 60, clamped to 20–240). Scaling is opt-in.
Without GPU timestamps, ema_gpu_ms uses elapsed frame time including CPU work.
Run interactively with NARA_RENDER_STATS=1 for primary-window Present interval
P50/P95 in ms, including CPU work and swapchain pacing.

Pass --skip once with a comma-separated list of targets
  grass,forest,tree-shadows,clouds,shadows,gi,fog,reflection,
  cloud-deck,hero-clouds,godrays,froxel-fog,particles

Controls:
  1–5 shots, Q/E nudge season, T time, Shift+P painterly, I ink, C auto-cycle, Space pause
  P PCF/PCSS, O glass (sorted/weighted OIT)
  F1 Spring, F2 Summer, F3 Autumn, F4 Winter, Shift+F3 GPU debug HUD
  Drag the season slider to preview, release to commit, or press Escape to cancel
  Free Orbit: right-drag to orbit, scroll to zoom";

#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShowcaseQuality {
    pub tier: RenderQualityTier,
    pub dyn_res: bool,
    pub target_fps: u32,
    pub skip_grass: bool,
    pub skip_forest: bool,
    pub skip_tree_shadows: bool,
    pub skip_clouds: bool,
    pub skip_water: bool,
    pub skip_post: bool,
    pub skip_shadows: bool,
    pub skip_gi: bool,
    pub skip_fog: bool,
    pub skip_cloud_deck: bool,
    pub skip_hero_clouds: bool,
    pub skip_godrays: bool,
    pub skip_froxel_fog: bool,
    pub skip_particles: bool,
    pub skip_reflection: bool,
    pub reflection_every_frame: bool,
}

impl Default for ShowcaseQuality {
    fn default() -> Self {
        Self {
            dyn_res: false,
            target_fps: 60,
            tier: if cfg!(target_arch = "wasm32") {
                RenderQualityTier::Medium
            } else {
                RenderQualityTier::High
            },
            skip_grass: false,
            skip_forest: false,
            skip_tree_shadows: false,
            skip_clouds: false,
            skip_water: false,
            skip_post: false,
            skip_shadows: false,
            skip_gi: false,
            skip_fog: false,
            skip_cloud_deck: false,
            skip_hero_clouds: false,
            skip_godrays: false,
            skip_froxel_fog: false,
            skip_particles: false,
            skip_reflection: false,
            reflection_every_frame: false,
        }
    }
}

impl ShowcaseQuality {
    #[cfg(not(target_arch = "wasm32"))]
    fn parse_resolution_flag(
        &mut self,
        flag: &str,
        args: &mut showcase_cli::Arguments<'_>,
    ) -> DemoResult<()> {
        match flag {
            "--dyn-res" => self.dyn_res = true,
            "--target-fps" => {
                self.target_fps = args
                    .unsigned(flag, "--target-fps requires an unsigned integer")?
                    .clamp(20, 240)
            }
            _ => unreachable!("undeclared resolution flag"),
        }
        Ok(())
    }

    fn resolution_config(self) -> DynamicResolutionConfig {
        DynamicResolutionConfig {
            enabled: self.dyn_res,
            target_frame_time_ms: 1000.0 / self.target_fps as f32,
            ..self.tier.dynamic_resolution_defaults()
        }
    }

    pub fn apply_skip(&mut self, list: &str) -> DemoResult<()> {
        for raw in list.split(',') {
            let token = raw.trim().to_ascii_lowercase();
            if token.is_empty() {
                continue;
            }
            match token.as_str() {
                "grass" | "foliage" => self.skip_grass = true,
                "forest" | "trees" => self.skip_forest = true,
                "tree-shadows" | "tree_shadows" => self.skip_tree_shadows = true,
                "clouds" => self.skip_clouds = true,
                "shadows" => self.skip_shadows = true,
                "gi" | "ddgi" => self.skip_gi = true,
                "fog" => self.skip_fog = true,
                "cloud-deck" => self.skip_cloud_deck = true,
                "hero-clouds" => self.skip_hero_clouds = true,
                "godrays" => self.skip_godrays = true,
                "froxel-fog" => self.skip_froxel_fog = true,
                "particles" => self.skip_particles = true,
                "reflection" | "reflections" => self.skip_reflection = true,
                other => {
                    return Err(format!(
                        "unknown --skip target {other:?} (expected grass|forest|tree-shadows|clouds|shadows|gi|fog|reflection|cloud-deck|hero-clouds|godrays|froxel-fog|particles)"
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    pub fn reflection_extent(self) -> Extent2d {
        let scale = self.tier.reflection_resolution_scale();
        Extent2d {
            width: ((640.0 * scale).round() as u32).clamp(160, 1280),
            height: ((360.0 * scale).round() as u32).clamp(90, 720),
        }
    }
}

pub fn setup_world(
    app: &mut App,
    target: RenderTarget,
    reflection_extent: Extent2d,
    initial_ctrl: SeasonController,
    quality: ShowcaseQuality,
    install_interactive_hud: bool,
) -> DemoResult<Entity> {
    let climate = initial_ctrl.climate();
    let env_history = EnvironmentHistory3d::new(climate.to_environment_frame());

    app.insert_resource(initial_ctrl.clone())?
        .insert_resource(quality)?
        .insert_resource(env_history)?;
    if quality.dyn_res {
        app.insert_resource(HostDynamicResolutionPolicy(quality.resolution_config()))?;
    }

    let camera_entity = {
        let world = app.world_mut()?;
        #[cfg(not(target_arch = "wasm32"))]
        pbr_policy::configure(&mut world.non_send_mut::<nara::render_wgpu::RenderPassRegistry>())?;
        materials::build_material_palette(world, &climate)?;
        if quality.skip_water
            || quality.skip_reflection
            || !quality.tier.planar_reflection_enabled()
        {
            terrain_river::spawn_terrain_and_river(world, None, &climate)?;
        } else {
            let mut reflection_rig = WaterPlanarReflectionRig3d::create(
                world,
                Vec3::new(0.0, BASIN_WATER_Y, 0.0),
                Vec3::Y,
                reflection_extent,
            )?;
            if !quality.reflection_every_frame {
                reflection_rig.set_refresh_policy(PlanarReflectionRefreshPolicy::EveryNFrames(2));
            }
            terrain_river::spawn_terrain_and_river(world, Some(&mut reflection_rig), &climate)?;
            if quality.dyn_res {
                world
                    .entity_mut(reflection_rig.camera_entity)
                    .insert(TemporalUpscaler {
                        backend: UpscalerPreference::Spatial,
                        ..upscaler(quality)
                    });
            }
            world.spawn(reflection_rig);
        }
        architecture::spawn_architecture(world, &climate)?;
        ecosystem::spawn_ecosystem(world, &climate)?;
        atmosphere::spawn_atmosphere_and_gi(world, &climate)?;
        let cam = cameras::spawn_cameras(world, target, &initial_ctrl);
        ecosystem::bind_particle_collision_camera(world, cam);
        atmosphere::install_camera_effects(world, cam);
        if quality.dyn_res {
            world.entity_mut(cam).insert(upscaler(quality));
        }
        sync_world_now(world);
        if install_interactive_hud && !quality.skip_post {
            atmosphere::stage_interactive_luts(world, &climate)?;
        }
        cam
    };

    if install_interactive_hud {
        hud::install_hud(app)?;
    }
    install_systems(app, install_interactive_hud)?;
    Ok(camera_entity)
}

fn install_systems(app: &mut App, interactive: bool) -> DemoResult<()> {
    if interactive {
        app.init_resource::<TransparencyMode>()?;
        app.add_systems(
            Update,
            (
                atmosphere::retire_lut_warmup,
                hud::apply_controls,
                render_shortcuts,
                tick_showcase_world,
                publish_season_cut,
                hud::refresh_readout,
            )
                .chain(),
        )?;
    } else {
        app.add_systems(Update, (tick_showcase_world, publish_season_cut).chain())?;
    }
    Ok(())
}

fn publish_season_cut(world: &mut World) {
    if world.resource::<ShowcaseRevisions>().pending_season_cut {
        world.resource_mut::<ShowcaseRevisions>().pending_season_cut = false;
        let camera = world.resource::<cameras::ShowcaseCameraRig>().camera_entity;
        world
            .entity_mut(camera)
            .insert(CameraLightingCut3d::default());
    }
}

fn render_shortcuts(
    keys: Res<ButtonInput<KeyCode>>,
    mut filter: ResMut<ShadowFilterMode>,
    mut transparency: ResMut<TransparencyMode>,
    mut glass: Local<bool>,
    mut commands: Commands,
) -> SystemResult {
    if keys.just_pressed(KeyCode::KeyP)
        && !keys.pressed(KeyCode::ShiftLeft)
        && !keys.pressed(KeyCode::ShiftRight)
    {
        render_modes::toggle_shadows(&mut filter);
    }
    if keys.just_pressed(KeyCode::KeyO) {
        render_modes::toggle_glass(
            &mut commands,
            &mut glass,
            &mut transparency,
            Vec3::new(-6.0, 4.1, 10.0),
            Vec2::new(6.0, 3.0),
        )?;
    }
    Ok(())
}

fn upscaler(quality: ShowcaseQuality) -> TemporalUpscaler {
    let config = quality.resolution_config();
    TemporalUpscaler {
        scale: RenderScalePolicy::Dynamic {
            min: config.min_scale,
            max: config.max_scale,
        },
        ..Default::default()
    }
}

#[cfg(test)]
fn scaled_extent(controller: &DynamicResolutionController, base: Extent2d) -> Extent2d {
    let (width, height) = controller.scaled_extent(base.width, base.height);
    Extent2d { width, height }
}

/// Immediately pushes the current [`SeasonController`] state into `EnvironmentHistory3d` and every
/// showcase subsystem (used during initial setup and deterministic `--verify` / `--full-matrix`).
pub fn sync_world_now(world: &mut World) {
    sync_world_step(world, 0.0, true);
}

#[derive(Clone, Copy, PartialEq)]
struct RevisionKey {
    season: f32,
    target_season: f32,
    time: TimeOfDay,
    surface: [f32; 4],
    shot: CameraShotKind,
}

/// Cached revision key and evaluated [`SeasonClimate`] shared with the HUD and web LUT warmup.
/// Stored inside the existing revision resource (inserted after world spawning) so no extra ECS
/// resource entity shifts entity-ID-seeded GPU particle emitters.
#[derive(Resource)]
pub(crate) struct ShowcaseRevisions {
    key: RevisionKey,
    pending_season_cut: bool,
    pub(crate) climate: SeasonClimate,
}

/// Advances [`EnvironmentHistory3d`] by `dt_seconds` (when `> 0`) and syncs all subsystems.
fn sync_world_step(world: &mut World, dt_seconds: f32, snap: bool) {
    let ctrl = world
        .get_resource::<SeasonController>()
        .cloned()
        .unwrap_or_default();
    let next = RevisionKey {
        season: ctrl.season_t,
        target_season: ctrl.target_season_t,
        time: ctrl.time_of_day,
        surface: [
            ctrl.snow_state,
            ctrl.wetness_state,
            ctrl.litter_state,
            ctrl.frost_state,
        ],
        shot: ctrl.active_shot,
    };
    let previous = world.get_resource::<ShowcaseRevisions>();
    let time_changed = previous.is_some_and(|old| old.key.time != next.time);
    let season_cut = snap
        || previous
            .is_some_and(|old| seasons::ring_delta(old.key.season, next.season).abs() > 0.25);
    let weather = time_changed || previous.is_none_or(|old| old.key.season != next.season);
    let climate_changed = weather || previous.is_none_or(|old| old.key.surface != next.surface);
    let snow_changed = previous.is_none_or(|old| old.key.surface[0] != next.surface[0]);
    let frost_changed = previous.is_none_or(|old| old.key.surface[3] != next.surface[3]);
    let shot_changed = previous.is_none_or(|old| old.key.shot != next.shot);
    let revision_changed = previous.is_none_or(|old| old.key != next);
    let climate = if !climate_changed && let Some(cached) = previous {
        cached.climate.clone()
    } else {
        ctrl.climate()
    };
    if let Some(mut history) = world.get_resource_mut::<EnvironmentHistory3d>() {
        if snap || (dt_seconds == 0.0 && climate_changed) {
            history.snap_preserving_wind_phase(climate.to_environment_frame());
        } else if dt_seconds > 0.0 {
            history.advance_with(climate.to_environment_frame(), f64::from(dt_seconds));
        }
    }
    if time_changed || snap {
        let camera = world.resource::<cameras::ShowcaseCameraRig>().camera_entity;
        world
            .entity_mut(camera)
            .insert(CameraLightingCut3d::default());
    }
    if revision_changed {
        world.insert_resource(ShowcaseRevisions {
            key: next,
            // Publish controller jumps after simulation and before reflection extraction.
            pending_season_cut: season_cut && !snap && !time_changed,
            climate: climate.clone(),
        });
    }
    if weather || snow_changed {
        materials::sync_material_palette(world, &ctrl, &climate);
    }
    if weather || frost_changed {
        terrain_river::sync_terrain_and_river(world, &ctrl, &climate);
    }
    if weather || snow_changed || frost_changed {
        ecosystem::sync_ecosystem(world, &ctrl, &climate);
    }
    architecture::sync_architecture(world, &ctrl, &climate);
    atmosphere::sync_atmosphere_and_gi(
        world,
        &ctrl,
        &climate,
        dt_seconds,
        snap,
        weather,
        shot_changed,
    );
    if snap || shot_changed || ctrl.active_shot == CameraShotKind::FreeOrbit {
        cameras::sync_cameras(world, &ctrl, snap);
    }
}

fn tick_showcase_world(world: &mut World) {
    let paused = world
        .get_resource::<SeasonController>()
        .is_some_and(|ctrl| ctrl.paused);
    if let Some(mut settings) = world.get_resource_mut::<RuntimeTimeSettings>() {
        let target_scale = if paused { 0.0 } else { 1.0 };
        if settings.time_scale() != target_scale {
            let _ = settings.set_time_scale(target_scale);
        }
    }
    let dt = if paused {
        0.0
    } else {
        world
            .get_resource::<VirtualTime>()
            .map_or(1.0 / 60.0, |time| time.delta_seconds().clamp(0.0, 0.1))
    };
    let previous = world
        .get_resource::<ShowcaseRevisions>()
        .map(|old| (old.key.season, old.key.target_season));
    if let Some(mut ctrl) = world.get_resource_mut::<SeasonController>() {
        if !paused {
            ctrl.advance(dt);
        } else if previous.is_some_and(|(season, target)| {
            season == ctrl.season_t && target != ctrl.target_season_t
        }) && ctrl.season_t != ctrl.target_season_t
        {
            let target = ctrl.target_season_t;
            let time = ctrl.time_of_day;
            ctrl.snap_to(target, time);
        }
    }
    sync_world_step(world, dt, false);
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult<()> {
    // The shared parser reserves --output-dir for --verify. Parse the other capture mode here.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.iter().any(|arg| arg == "--full-matrix") {
        if args.iter().any(|arg| arg == "--help" || arg == "-h") {
            println!("{HELP}");
            return Ok(());
        }
        let mut flags = args.iter().filter(|arg| *arg == "--full-matrix");
        let mut remaining = args.iter().filter(|arg| *arg != "--full-matrix");
        let output = match (
            flags.nth(1),
            remaining.next(),
            remaining.next(),
            remaining.next(),
        ) {
            (None, None, None, None) => None,
            (None, Some(flag), Some(dir), None)
                if flag == "--output-dir"
                    && !dir.is_empty()
                    && !dir.as_encoded_bytes().starts_with(b"-") =>
            {
                Some(PathBuf::from(dir))
            }
            _ => return Err("usage: ghibli_seasons --full-matrix [--output-dir DIR]".into()),
        };
        return runner::run_full_matrix(output.as_deref());
    }

    let mut season = SeasonId::Spring;
    let mut time = TimeOfDay::Noon;
    let mut shot = CameraShotKind::HeroPanorama;
    let mut raw_pbr = false;
    let mut quality = ShowcaseQuality::default();
    let mut out_dir = None;
    let options = Options {
        benchmark_warmup: Some(runner::WARMUP_FRAMES),
        scene_flags: &[
            "--season",
            "--time",
            "--shot",
            "--raw-pbr",
            "--reflection-every-frame",
            "--quality",
            "--dyn-res",
            "--target-fps",
            "--lite",
            "--skip",
        ],
        standalone_flag: Some("--out-dir"),
    };
    let experiment = experiment::parse(args, &mut quality)?;
    let Some(mode) = experiment.mode(options, |flag, args| {
        match flag {
            "--out-dir" => out_dir = Some(PathBuf::from(args.value(flag)?)),
            "--season" => season = args.text(flag)?.parse()?,
            "--time" => time = args.text(flag)?.parse()?,
            "--shot" => {
                shot = match args.text(flag)?.trim().to_ascii_lowercase().as_str() {
                    "panorama" => CameraShotKind::HeroPanorama,
                    "creek_walk" | "creek" => CameraShotKind::CreekWalk,
                    "closeup" | "close" => CameraShotKind::IntimateCloseup,
                    "witness" => CameraShotKind::SeasonWitness,
                    "orbit" => CameraShotKind::FreeOrbit,
                    other => {
                        return Err(format!(
                            "unknown shot {other:?} (expected panorama|creek_walk|closeup|witness|orbit)"
                        )
                        .into());
                    }
                };
            }
            "--raw-pbr" => raw_pbr = true,
            "--reflection-every-frame" => quality.reflection_every_frame = true,
            "--quality" => quality.tier = args.text(flag)?.parse()?,
            "--dyn-res" | "--target-fps" => quality.parse_resolution_flag(flag, args)?,
            "--lite" => quality.tier = RenderQualityTier::Medium,
            "--skip" => quality.apply_skip(&args.text(flag)?)?,
            _ => unreachable!("undeclared showcase option {flag}"),
        }
        Ok(())
    }) else {
        return Ok(());
    };

    match mode {
        Mode::Verify { output_dir } => {
            if output_dir.is_some() && out_dir.is_some() {
                return Err("specify only one of --output-dir and --out-dir".into());
            }
            runner::run_verify(
                output_dir.or(out_dir).as_deref(),
                quality,
                experiment.report.as_deref(),
            )
        }
        _ if out_dir.is_some() => Err("--out-dir requires --verify".into()),
        Mode::Bench { extent, frames } => runner::run_bench(
            runner::Benchmark {
                extent,
                frames: u64::from(frames),
                season,
                time,
                shot,
                raw_pbr,
                quality,
            },
            experiment.report.as_deref(),
        ),
        Mode::Interactive => interactive(season, time, shot, raw_pbr, quality),
    }
}

fn interactive(
    season: SeasonId,
    time: TimeOfDay,
    shot: CameraShotKind,
    raw_pbr: bool,
    quality: ShowcaseQuality,
) -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("The Mill of Four Winds | 纸灯溪")
            .with_window_size(1600, 900)
            .without_gamepad(),
    )?;
    let mut ctrl = SeasonController::at(season.season_t(), time);
    ctrl.active_shot = shot;
    if raw_pbr {
        ctrl.painterly_enabled = false;
        ctrl.ink_enabled = false;
    }
    setup_world(
        &mut app,
        RenderTarget::PrimaryWindow,
        quality.reflection_extent(),
        ctrl,
        quality,
        true,
    )?;
    app.run()?;
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod resolution_tests {
    use super::*;

    #[test]
    fn season_jumps_publish_one_lighting_cut_before_extraction() -> DemoResult<()> {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen())?;
        let quality = ShowcaseQuality::default();
        let camera = setup_world(
            &mut app,
            RenderTarget::PrimaryWindow,
            quality.reflection_extent(),
            SeasonController::at(0., TimeOfDay::Noon),
            quality,
            false,
        )?;
        let world = app.world_mut()?;
        world.resource_mut::<SeasonController>().paused = true;
        let mut update = nara::ecs::Schedule::default();
        update.add_systems((tick_showcase_world, publish_season_cut).chain());
        let cut = |world: &World| *world.get::<CameraLightingCut3d>(camera).unwrap();
        for (season, changed) in [
            (0.25, false),
            (0.51, true),
            (0.51, false),
            (0., true),
            (3.99, false),
            (0.01, false),
            (3.99, false),
        ] {
            let before = cut(world);
            world
                .resource_mut::<SeasonController>()
                .snap_to(season, TimeOfDay::Noon);
            update.run(world);
            assert_eq!(cut(world) != before, changed);
        }
        let before = cut(world);
        sync_world_now(world);
        assert_ne!(cut(world), before);
        Ok(())
    }

    fn parse(words: &[&str]) -> DemoResult<ShowcaseQuality> {
        let mut quality = ShowcaseQuality::default();
        showcase_cli::parse_args(
            words.iter().map(std::ffi::OsString::from),
            Options {
                scene_flags: &["--dyn-res", "--target-fps"],
                benchmark_warmup: Some(runner::WARMUP_FRAMES),
                ..Default::default()
            },
            |flag, args| quality.parse_resolution_flag(flag, args),
        )?;
        Ok(quality)
    }

    #[test]
    fn resolution_flags_are_opt_in_and_clamp_fps() {
        assert!(!parse(&[]).unwrap().dyn_res);
        assert_eq!(parse(&["--dyn-res"]).unwrap().target_fps, 60);
        let off = parse(&["--target-fps", "5"]).unwrap();
        assert!(!off.dyn_res);
        assert_eq!(off.target_fps, 20);
        let on = parse(&["--bench", "--target-fps", "999", "--dyn-res"]).unwrap();
        assert!(on.dyn_res);
        assert_eq!(on.resolution_config().target_frame_time_ms, 1000.0 / 240.0);
        for invalid in [
            ["--verify", "--dyn-res"],
            ["--dyn-res", "--dyn-res"],
            ["--target-fps", "NaN"],
        ] {
            assert!(parse(&invalid).is_err());
        }
        assert!(parse(&["--target-fps"]).is_err());
    }

    #[test]
    fn scaling_uses_the_original_extent_and_quality_floor() {
        let quality = parse(&["--dyn-res", "--target-fps", "120"]).unwrap();
        let config = quality.resolution_config();
        let mut controller = DynamicResolutionController::default();
        let base = quality.reflection_extent();
        for _ in 0..120 {
            controller.record_gpu_frame_ms(&config, 15.0);
        }
        assert_eq!(
            controller.current_scale(),
            quality.tier.dynamic_resolution_defaults().min_scale
        );
        let reduced = scaled_extent(&controller, base);
        assert!(reduced.width < base.width && reduced.height < base.height);
        assert_eq!((reduced.width % 2, reduced.height % 2), (0, 0));
        for _ in 0..180 {
            controller.record_gpu_frame_ms(&config, 1.0);
        }
        assert_eq!(scaled_extent(&controller, base), base);
    }
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive(
    SeasonId::Spring,
    TimeOfDay::Noon,
    CameraShotKind::HeroPanorama,
    false,
    ShowcaseQuality::default()
));

#[cfg(test)]
#[test]
fn ghibli_seasons_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app, true).unwrap();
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
