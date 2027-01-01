//! Builds the valley from deterministic height, color, and geometry recipes.

mod atmosphere;
mod cafe;
mod cyclist;
mod groves;
mod landscape;
mod models;
mod roadside;

use crate::{
    DemoResult,
    pipeline::{PainterlyPostProcess, PainterlySettings},
};
pub use atmosphere::TimePreset;
use atmosphere::{handle_keys, spawn_atmosphere};
use cafe::build_cafe;
use cyclist::{animate_cyclist, build_cyclist};
use groves::plant_groves;
use landscape::{heightfield, spawn_landscape};
use models::{Palette, Shapes};
use nara::{prelude::*, render_wgpu::RenderPassRegistry};
use roadside::{build_bridge, build_roadside};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SceneMotion {
    Interactive,
    #[cfg(not(target_arch = "wasm32"))]
    Benchmark,
    Still,
}

pub fn setup_world(
    app: &mut App,
    target: RenderTarget,
    settings: PainterlySettings,
    preset: TimePreset,
    motion: SceneMotion,
) -> DemoResult<()> {
    let field = Arc::new(heightfield()?);
    let shapes = Shapes::new()?;
    let palette = Palette::new();
    let world = app.world_mut()?;
    world.insert_resource(settings);
    world.insert_resource(preset);
    world.spawn((
        Name::new("WorldWind"),
        WorldWind3d {
            direction: Vec2::new(0.82, 0.57).normalize(),
            speed: 6.5,
            gust_strength: 0.35,
            ..Default::default()
        },
    ));
    world.insert_resource(ShadowConfig3d {
        static_cascade_cache: true,
        cascade_resolution: 1536,
        shadow_distance: 123.0,
        softness: 1.7,
        ..Default::default()
    });
    spawn_atmosphere(world, target, preset, motion);
    spawn_landscape(world, &field)?;
    let lanterns = build_cafe(world, &shapes, &palette, &field)?;
    build_bridge(world, &shapes, &palette, &field);
    build_roadside(world, &shapes, &palette, &field)?;
    plant_groves(world, &field)?;
    build_cyclist(world, &shapes, &palette, field)?;

    world
        .non_send_mut::<RenderPassRegistry>()
        .register_post_process(
            PainterlyPostProcess::ID,
            PostProcessStage::BeforeToneMapping,
            PainterlyPostProcess::new(target, lanterns),
        )?;
    install_systems(app, motion)?;
    Ok(())
}

fn install_systems(app: &mut App, motion: SceneMotion) -> Result<(), PluginError> {
    if motion == SceneMotion::Interactive {
        app.add_systems(CoreStage::Update, handle_keys)?;
    }
    if motion != SceneMotion::Still {
        app.add_systems(CoreStage::Update, animate_cyclist)?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn painterly_world_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app, SceneMotion::Interactive).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
