//! Backend-neutral sprite and tilemap render preparation.
//!
//! Within a view, draws paint in ascending order of resolved layer and painter depth, then
//! ascending sort key and descending world Y. Equal keys use hierarchy order within each
//! root and entity index across roots.

pub(crate) mod capacity;
#[cfg(feature = "wgpu")]
pub(crate) mod clip;
mod extract;
pub use extract::{ExtractSpritesWithoutViews, scene_order, sprite_quads};
#[cfg(feature = "wgpu")]
pub(crate) mod presentation;
mod queue;
#[cfg(feature = "wgpu")]
pub(crate) mod scene;
#[cfg(feature = "wgpu")]
pub(crate) mod subtrees;
pub(crate) mod surface;
mod tile_chunks;
mod types;

#[cfg(test)]
#[path = "../../tests/unit/sprite_render/tests/mod.rs"]
mod tests;

use nara_app::{App, CoreStage, Plugin, PluginError};
use nara_ecs::schedule::IntoScheduleConfigs;
use nara_render_core::runtime_integration::RenderExtractSet;

use crate::material::register_sprite_material_loader;
use crate::sprite_render::extract::extract_sprites;
pub(crate) use crate::sprite_render::extract::request_textures;
#[cfg(feature = "wgpu")]
pub(crate) use crate::sprite_render::extract::{capture_material, retains_tile_geometry};
#[cfg(test)]
use crate::sprite_render::queue::{
    build_sprite_batches, compare_queued_sprite_items, world_to_clip_instance,
};
use crate::sprite_render::queue::{queue_sprites, sort_and_batch_sprites};
pub use crate::sprite_render::types::SpriteRenderStats;
#[doc(hidden)]
pub use crate::sprite_render::types::SpriteTileChunk;
pub(crate) use crate::sprite_render::types::{
    ExtractedSprite, ExtractedSpriteKind, ExtractedSprites, NormalMapState, PreparedMaterial2d,
    PreparedTexture2d, QueuedSpriteItem, QueuedSpriteItems, SpriteBatch, SpriteBatchKind,
    SpriteBatches, SpriteInstance, SpriteMaterialKey, TextureUvRect,
};
use crate::trail::record_trails;
#[cfg(feature = "wgpu")]
pub(crate) use extract::GlyphFrame;
pub use extract::{GlyphDiagnostic, Text2dLayoutCache, Text2dLayoutStats};

/// Read-only packet and geometry integration used by the first-party backend and Editor.
#[doc(hidden)]
pub mod batching {
    pub use super::extract::ExtractSpritesWithoutViews;
    pub use super::types::SpriteInstances;
    pub use crate::sprite_render::types::{
        ExtractedSprite, ExtractedSpriteKind, ExtractedSprites, NormalMapState, PreparedMaterial2d,
        PreparedTexture2d, QueuedSpriteItem, QueuedSpriteItems, SpriteBatch, SpriteBatchKind,
        SpriteBatches, SpriteInstance, SpriteMaterialKey, TextureUvRect,
    };
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SpriteRenderPlugin;

pub const SPRITE_RENDER_PLUGIN_ID: nara_app::PluginId =
    nara_app::PluginId::new("nara.sprite-render");
const SPRITE_RENDER_PLUGIN_REQUIREMENTS: &[nara_app::PluginId] = &[
    nara_render_core::RENDER_PLUGIN_ID,
    nara_render_core::image::IMAGE_PREPARE_PLUGIN_ID,
];
pub const SPRITE_RENDER_PLUGIN_DECLARATION: nara_app::PluginDeclaration =
    nara_app::PluginDeclaration::new(SPRITE_RENDER_PLUGIN_ID, nara_app::PluginCategory::Render)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
        .requires_plugins(SPRITE_RENDER_PLUGIN_REQUIREMENTS);

impl Plugin for SpriteRenderPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        &SPRITE_RENDER_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::register_resetting_state::<crate::Trail2d, crate::Trail2dState>(
            app,
            SPRITE_RENDER_PLUGIN_ID,
        )?;
        register_sprite_material_loader(app)?;
        app.init_resource::<nara_render_data::GlyphResidencyCache>()?;
        app.init_resource::<nara_asset::Assets<nara_render_data::FontAtlas2d>>()?;
        app.world_mut()?
            .register_component::<nara_render_data::Text2d>();
        app.init_resource::<crate::tilemap::TileAnimationClock>()?;
        app.add_systems(
            CoreStage::Update,
            |time: nara_ecs::Res<nara_app::VirtualTime>,
             mut clock: nara_ecs::ResMut<crate::tilemap::TileAnimationClock>| {
                clock.advance(time.delta)
            },
        )?;
        app.init_resource::<ExtractedSprites>()?;
        app.init_resource::<extract::ExtractedSpriteScratch>()?;
        app.init_resource::<QueuedSpriteItems>()?;
        app.insert_resource(SpriteBatches::new())?;
        app.init_resource::<SpriteRenderStats>()?;
        app.add_systems(
            nara_scene::spatial::WorldOriginRebase,
            crate::trail::rebase_trails
                .in_set(nara_scene::spatial::OriginRebaseHandlerSet::Particles2d)
                .after(crate::particles::rebase_particles),
        )?;
        app.add_systems(
            CoreStage::Extract,
            (extract::request_textures, record_trails, extract_sprites)
                .chain()
                .after(RenderExtractSet::Views)
                .before(nara_scene::spatial::SpatialExtractSet::PublishViews),
        )?;
        app.add_systems(CoreStage::Queue, queue_sprites)?;
        app.add_systems(CoreStage::Sort, sort_and_batch_sprites)?;
        #[cfg(feature = "wgpu")]
        {
            use nara_render_core::gpu::{GpuDeviceRequirements, RenderPassRegistry};
            subtrees::install(app)?;
            app.init_resource::<scene::ExtractedScene2d>()?;
            crate::gpu::install_gpu_particles(app)?;
            app.add_systems(
                CoreStage::Extract,
                subtrees::extract_subtrees
                    .after(extract::request_textures)
                    .before(nara_scene::spatial::SpatialExtractSet::PublishViews),
            )?;
            app.init_resource::<nara_render_core::PresentedSpritePicks2d>()?;
            app.init_resource::<crate::lighting::LightingDiagnostics2d>()?;
            app.init_resource::<crate::gpu::MaterialDrawDiagnostics2d>()?;
            app.init_resource::<crate::Gi2dStatus>()?
                .init_resource::<crate::Gi2dDiagnostics>()?
                .init_resource::<crate::Gi2dBudget>()?
                .add_systems(
                    CoreStage::Extract,
                    crate::lighting::publish_gi
                        .after(extract_sprites)
                        .before(nara_scene::spatial::SpatialExtractSet::PublishViews),
                )?;
            let world = app.world_mut()?;
            let mut requirements = world.get_resource_or_init::<GpuDeviceRequirements>();
            requirements.optional_immediate_size = requirements
                .optional_immediate_size
                .max(crate::gpu::TILE_VIEW_BYTES);
            world.init_non_send::<RenderPassRegistry>();
            crate::gpu::SpriteTilePass::register(&mut world.non_send_mut::<RenderPassRegistry>())
                .map_err(|error| PluginError::SetupFailed {
                plugin: SPRITE_RENDER_PLUGIN_ID,
                message: error.to_string(),
            })?;
        }
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_sprite_material_loader(app)
    }
}

pub mod prelude {
    pub use crate::sprite_render::{SpriteRenderPlugin, SpriteRenderStats};
}
