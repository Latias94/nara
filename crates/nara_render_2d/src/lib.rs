//! Two-dimensional cameras, drawing, and optional runtime integration.
//!
//! The `runtime` feature enables camera extraction and plugins.

#[cfg(feature = "animation")]
pub mod animation;
#[cfg(feature = "runtime")]
pub mod camera;
#[cfg(feature = "wgpu")]
pub mod gpu;
#[cfg(feature = "sprite-render")]
pub mod lighting;
#[cfg(feature = "material")]
pub mod material;
#[cfg(feature = "sprites")]
pub mod mesh2d;
#[cfg(feature = "sprites")]
#[path = "picking/mesh.rs"]
mod mesh_picking;
#[cfg(feature = "sprites")]
pub mod particles;
#[cfg(feature = "sprites")]
pub mod picking;
#[cfg(feature = "sprites")]
pub use mesh_picking::{pick_mesh_2d, pick_mesh_pointer_2d};
#[cfg(feature = "sprites")]
pub mod sprite;
#[cfg(feature = "sprite-render")]
pub mod sprite_render;
#[cfg(feature = "tiles")]
pub mod tilemap;
#[cfg(feature = "sprite-render")]
pub mod trail;

#[cfg(feature = "runtime")]
pub use camera::{CAMERA_2D_PLUGIN_ID, Camera2d, Camera2dPlugin};
#[cfg(all(feature = "sprite-render", feature = "wgpu"))]
pub use gpu::GpuParticleEmitterState2d;
pub use nara_render_data::{
    Aabb2d, Bone2d, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d, GpuParticleEmitter2d,
    GpuParticleSpawnShape2d, MAX_GPU_PARTICLES_PER_EMITTER_2D, MeshSkin2d, MultiMesh2d,
    MultiMesh2dInstance, MultiMesh2dInstances, MultiMesh2dInstancesError, Pickable2d, RenderLayers,
    Skeleton2d, SkeletonEntity2d, SkinWeight2d, Trail2d,
};
#[cfg(feature = "sprites")]
pub use picking::{PointerPickEvent2d, RayPick2d, pick_2d};
#[cfg(feature = "picking-input")]
pub use picking::{RAY_PICK_2D_PLUGIN_ID, RayPick2dPlugin};
#[cfg(feature = "sprite-render")]
pub use trail::Trail2dState;

/// Cameras, drawing components, assets, and plugins for ordinary 2D rendering.
pub mod prelude {
    #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
    pub use crate::GpuParticleEmitterState2d;
    #[cfg(feature = "picking-input")]
    pub use crate::RayPick2dPlugin;
    #[cfg(feature = "animation")]
    pub use crate::animation::{
        Clip, Frame, PlaybackMode, SpriteAnimationClock, SpriteAnimationEvent,
        SpriteAnimationPlugin, SpriteAnimationSet, SpriteAnimator,
    };
    #[cfg(feature = "runtime")]
    pub use crate::camera::{
        Camera2d, Camera2dPlugin, CameraBounds2d, CameraBrain2d, CameraFraming2d, CameraRig2d,
        CameraRig2dPlugin, CameraShake2d, CameraShake2dState, CameraTarget2d, CameraTargetGroup2d,
        CameraTracking2d, ParallaxLayer2d, VirtualCamera2d,
    };
    #[cfg(feature = "material")]
    pub use crate::material::SamplerDescriptor;
    #[cfg(all(feature = "sprites", feature = "image-runtime"))]
    pub use crate::mesh2d::Mesh2dSourceHydrationPlugin;
    #[cfg(feature = "sprite-source-hydration")]
    pub use crate::sprite::SpriteSourceHydrationPlugin;
    #[cfg(feature = "tilemap-source-hydration")]
    pub use crate::tilemap::TilemapSourceHydrationPlugin;
    #[cfg(feature = "tiles")]
    pub use crate::tilemap::{
        TileAtlasLayout, TileAutotileRule, TileCell, TileCoord, TileDefinition, TileIndex,
        TileLayer, TileNeighborMatch, TileRotation, TileRuleCandidate, TileRuleNeighbors, TileSet,
        TileSetAsset, TileTerrain, TileTerrainId, Tilemap,
    };
    pub use crate::{
        Bone2d, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d, GpuParticleEmitter2d,
        GpuParticleSpawnShape2d, MeshSkin2d, MultiMesh2d, MultiMesh2dInstance,
        MultiMesh2dInstances, Pickable2d, RenderLayers, Skeleton2d, SkeletonEntity2d, SkinWeight2d,
        Trail2d,
    };
    #[cfg(feature = "sprites")]
    pub use crate::{
        PointerPickEvent2d, RayPick2d,
        mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dError, Mesh2dPlugin, Mesh2dSource, Mesh2dVertex},
        particles::{
            EmissionShape2d, ParticleClock2d, ParticleColorRamp2d, ParticleColorStop2d,
            ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterState2d, ParticlePlugin,
            ParticleRange2d, ParticleSizeRamp2d, ParticleSizeStop2d,
        },
        pick_2d, pick_mesh_2d, pick_mesh_pointer_2d,
        sprite::{NineSlice, Sprite, SpriteMaterial, SpriteScaleMode},
    };
    #[cfg(feature = "sprite-render")]
    pub use crate::{
        Trail2dState,
        lighting::{
            LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, LightingDefaults2d,
            PointLight2d, SpotLight2d, Unlit2d,
        },
        sprite_render::{SpriteRenderPlugin, SpriteRenderStats},
    };
    #[cfg(feature = "image")]
    pub use nara_render_core::image::ImageAsset;
    pub use nara_render_data::{AlphaMode2d, SpriteAnchor, TextureRegion};
}

#[cfg(feature = "runtime")]
fn register_resetting_state<T, R>(
    app: &mut nara_app::App,
    plugin: nara_app::PluginId,
) -> Result<(), nara_app::PluginError>
where
    T: nara_ecs::Component,
    R: nara_ecs::Component<Mutability = nara_ecs::bevy_ecs::component::Mutable> + Default,
{
    use std::any::type_name;

    app.register_required_components::<T, R>(plugin)?;
    let world = app.world_mut()?;
    let component = world.register_component::<T>();
    let setup_error = |reason| nara_app::PluginError::SetupFailed {
        plugin,
        message: format!(
            "cannot register a removal hook for {}: {reason}",
            type_name::<T>()
        ),
    };
    if world
        .archetypes()
        .component_index()
        .contains_key(&component)
    {
        return Err(setup_error("an archetype already contains the component"));
    }
    world
        .register_component_hooks::<T>()
        .try_on_remove(|mut world, context| {
            if let Some(mut state) = world.get_mut::<R>(context.entity) {
                *state = R::default();
            }
        })
        .ok_or_else(|| setup_error("a removal hook is already registered"))?;
    Ok(())
}

#[doc(hidden)]
pub(crate) mod shader;
