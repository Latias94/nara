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

#[cfg(test)]
#[test]
fn valley_uses_impostor_groves_and_distant_terrain_effects() -> DemoResult<()> {
    use nara::{asset::AssetResolver, render3d::MultiMeshDistanceLink};

    let mut app = App::new();
    app.add_plugin(AssetPlugin)?;
    let world = app.world_mut()?;
    world.init_non_send::<RenderPassRegistry>();
    setup_world(
        &mut app,
        RenderTarget::PrimaryWindow,
        PainterlySettings::default(),
        TimePreset::Afternoon,
        SceneMotion::Still,
    )?;

    let world = app.world_mut()?;
    let mut grove_sizes = Vec::new();
    for (bark, link) in world
        .query::<(&MultiMesh3d, &MultiMeshDistanceLink)>()
        .iter(world)
    {
        let canopy = world.get::<MultiMesh3d>(link.0).expect("linked canopy");
        assert_eq!(bark.instances, canopy.instances);
        grove_sizes.push(bark.instances.as_slice().len());
        assert_eq!(bark.max_distance, Some(84.0));
        assert_eq!(bark.lods.len(), 2);
        assert_eq!(canopy.lods.len(), 3);
        for (lod, distance) in canopy.lods.iter().zip([28.0, 56.0, 84.0]) {
            assert_eq!(lod.min_distance, distance);
        }
        let impostor = &canopy.lods[2];
        let quad = AssetResolver::resolve(world, Some(&impostor.mesh))
            .value
            .expect("impostor quad");
        assert_eq!(quad.indices().len(), 6);
        let material = AssetResolver::resolve(world, impostor.material.as_ref())
            .value
            .expect("impostor material");
        let shader_binding = material
            .descriptor()
            .custom_shader
            .as_ref()
            .expect("impostor custom shader binding");
        assert!(
            AssetResolver::resolve(
                world,
                Some(&nara::asset::AssetSlot::<Shader3dAsset>::Product(
                    shader_binding.shader
                ))
            )
            .value
            .is_some(),
            "impostor shader must resolve under AssetPlugin"
        );
        assert_eq!(material.textures().count(), 2);
        for texture in material.textures() {
            assert!(
                texture.resolve(world).is_some(),
                "impostor textures must resolve under AssetPlugin"
            );
        }
    }
    grove_sizes.sort_unstable();
    assert_eq!(grove_sizes, [10, 18, 27]);
    let mut tree_textures = 0usize;
    for (material, _) in world
        .query::<(&StandardMaterial, &MultiMesh3d)>()
        .iter(world)
    {
        let asset = AssetResolver::resolve(world, Some(&material.0))
            .value
            .expect("grove stock material");
        for texture in asset.textures() {
            assert!(
                texture.resolve(world).is_some(),
                "grove stock textures must resolve under AssetPlugin"
            );
            tree_textures += 1;
        }
    }
    assert!(
        tree_textures >= 9,
        "expected bark/normal/canopy textures across 3 groves"
    );

    let terrain = &world.query::<&Terrain3d>().single(world)?.settings;
    assert_eq!(terrain.steep_triplanar_start, 0.18);
    assert_eq!(terrain.steep_triplanar_end, 0.48);
    assert_eq!(terrain.macro_uv_scale, 0.015);
    assert_eq!(terrain.macro_blend_strength, 0.20);
    assert!(
        terrain.layers[1..=3]
            .iter()
            .all(|layer| layer.albedo_texture.is_some())
    );
    assert_eq!(terrain.far_shadow_steps, 12);
    assert_eq!(terrain.far_shadow_max_distance, 220.0);

    assert_eq!(world.query::<&Fog3d>().iter(world).count(), 0);
    let fog = world.query::<&VolumetricFog3d>().single(world)?;
    assert!(fog.enabled && fog.aerial_perspective.enabled);
    assert_eq!(fog.base_density, 0.0);
    assert_eq!(fog.max_distance, 68.0);
    Ok(())
}
