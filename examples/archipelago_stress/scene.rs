//! Shared archipelago scene for the desktop host and the fixed-time capture runner.

mod atmosphere;
mod boats;
mod coast;
mod explorer;
mod groves;
mod lighting;
mod parts;
mod terrain;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod vessels;

use crate::DemoResult;
use nara::{prelude::*, world3d::interactors::extract_world_interactors};
use std::sync::Arc;

pub use atmosphere::{Ocean, Preset};
use atmosphere::{controls, spawn_atmosphere};
use boats::{follow_boats, spawn_boats, steer_boats, update_spray};
use coast::{spawn_basalt, spawn_coastal_details, spawn_lighthouse};
use explorer::{animate_explorer, spawn_explorer};
#[cfg(not(target_arch = "wasm32"))]
pub use groves::export_tree;
use groves::spawn_trees;
use lighting::light_and_weather;
use parts::Primitives;
use terrain::{build_heightfield, spawn_terrain};
use vessels::billow_sails;

#[derive(Resource)]
struct Island {
    heightfield: Arc<Heightfield3dAsset>,
    world_position: [f64; 3],
}

impl Island {
    fn local_center(&self, origin: &WorldOriginOffset3d) -> Vec3 {
        origin.world_f64_to_local(self.world_position)
    }
}

#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "native probes inspect these scene handles")
)]
pub struct SceneHandles {
    pub camera: Entity,
    pub sailboat: Entity,
    pub skiff: Entity,
    pub terrain: Entity,
    pub water: Entity,
    pub rocks: Entity,
}

#[cfg(not(target_arch = "wasm32"))]
pub const REBASE_METRES: f32 = 50_000.0;
pub const TAA_SAMPLES: u32 = 8;
pub const TAA: TaaSettings = TaaSettings {
    enabled: true,
    blend_factor: 0.92,
    variance_gamma: 1.25,
    sharpen_strength: 0.17,
};

#[cfg(not(target_arch = "wasm32"))]
pub fn place_far_from_origin(world: &mut World) {
    let translation = Vec3::X * REBASE_METRES;
    world.resource_mut::<Island>().world_position = translation.as_dvec3().to_array();
    for mut pose in world
        .query_filtered::<&mut Transform, Without<ChildOf>>()
        .iter_mut(world)
    {
        pose.translation += translation;
    }
    world.insert_resource(FloatingOriginSettings3d {
        enabled: false,
        grid_snap: REBASE_METRES,
        ..Default::default()
    });
}

pub fn setup(
    app: &mut App,
    target: RenderTarget,
    preset: Preset,
    ocean: Ocean,
    interactive: bool,
) -> DemoResult<SceneHandles> {
    let field = Arc::new(build_heightfield()?);
    #[cfg(target_arch = "wasm32")]
    let shadow_config = {
        let tier = RenderQualityTier::Medium;
        ShadowConfig3d {
            static_cascade_cache: true,
            shadow_distance: 210.0 * tier.shadow_distance_scale(),
            cascade_resolution: ((2048.0 * tier.shadow_resolution_scale()).round() as u32)
                .clamp(512, 4096),
            softness: 1.35,
            ..Default::default()
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let shadow_config = ShadowConfig3d {
        static_cascade_cache: true,
        shadow_distance: 210.0,
        cascade_resolution: 2048,
        softness: 1.35,
        ..Default::default()
    };
    app.insert_resource(Island {
        heightfield: Arc::clone(&field),
        world_position: [0.0; 3],
    })?
    .insert_resource(shadow_config)?;
    #[cfg(target_arch = "wasm32")]
    app.insert_resource(GpuDrivenConfig::for_quality_tier(RenderQualityTier::Medium))?;

    let world = app.world_mut()?;
    world.spawn(WorldWind3d {
        direction: Vec2::new(0.84, 0.54).normalize(),
        speed: 11.0,
        gust_strength: 0.42,
        ..Default::default()
    });
    let camera = spawn_atmosphere(world, target, preset, interactive)?;
    let terrain = spawn_terrain(world, &field)?;
    spawn_trees(world, &field)?;
    let props = Primitives::new()?;
    spawn_lighthouse(world, &field, &props)?;
    spawn_coastal_details(world, &props);
    let rocks = spawn_basalt(world, &field)?;
    spawn_explorer(world, &field, &props)?;

    let ocean = ocean.surface();
    let water = world.spawn((Name::new("Archipelago ocean"), ocean)).id();
    let (sailboat, skiff) = spawn_boats(world, &props, ocean)?;

    install_systems(app, interactive)?;
    Ok(SceneHandles {
        camera,
        sailboat,
        skiff,
        terrain,
        water,
        rocks,
    })
}

fn smooth(edge0: f32, edge1: f32, value: f32) -> f32 {
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn install_systems(app: &mut App, interactive: bool) -> Result<(), PluginError> {
    app.add_systems(
        Update,
        (animate_explorer, billow_sails, follow_boats).chain(),
    )?;
    app.add_systems(
        FixedUpdate,
        steer_boats
            .in_set(FixedUpdateSet::Simulate)
            .before(Physics3dSet::Step),
    )?;
    app.add_systems(
        PostUpdate,
        (light_and_weather, update_spray.after(light_and_weather))
            .after(extract_world_interactors)
            .before(VfxSimulationSet),
    )?;
    if interactive {
        app.add_systems(PreUpdate, controls)?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn archipelago_stress_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app, true).unwrap();
    for stage in [PreUpdate, Update, FixedUpdate, PostUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
