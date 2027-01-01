#![cfg_attr(not(test), forbid(unsafe_code))]

//! Two-dimensional cameras, drawing, and optional runtime integration.
//!
//! The `runtime` feature enables camera extraction and plugins.

/// Canonicalizes `f32` cache keys so `-0.0` matches `+0.0` and all `NaN` payloads compare equal.
#[cfg(feature = "sprite-render")]
pub(crate) fn canonical_f32_bits(value: f32) -> u32 {
    if value.is_nan() {
        f32::NAN.to_bits()
    } else if value == 0.0 {
        0
    } else {
        value.to_bits()
    }
}

/// Bit-canonical tilemap projection cache key that treats unchanged `NaN` or `-0.0` side lengths
/// as equal without rebuilding chunks or resetting occluder caches every frame.
#[cfg(feature = "sprite-render")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectionKey {
    #[default]
    Orthogonal,
    IsometricDiamond,
    IsometricStaggered {
        axis: crate::tilemap::TileStaggerAxis,
        index: crate::tilemap::TileStaggerIndex,
    },
    HexPointy {
        stagger_index: crate::tilemap::TileStaggerIndex,
        hex_side_length: u32,
    },
    HexFlat {
        stagger_index: crate::tilemap::TileStaggerIndex,
        hex_side_length: u32,
    },
}

#[cfg(feature = "sprite-render")]
impl From<crate::tilemap::TileGridProjection2d> for ProjectionKey {
    fn from(projection: crate::tilemap::TileGridProjection2d) -> Self {
        use crate::tilemap::TileGridProjection2d;
        match projection {
            TileGridProjection2d::Orthogonal => Self::Orthogonal,
            TileGridProjection2d::IsometricDiamond => Self::IsometricDiamond,
            TileGridProjection2d::IsometricStaggered { axis, index } => {
                Self::IsometricStaggered { axis, index }
            }
            TileGridProjection2d::HexPointy {
                stagger_index,
                hex_side_length,
            } => Self::HexPointy {
                stagger_index,
                hex_side_length: canonical_f32_bits(hex_side_length),
            },
            TileGridProjection2d::HexFlat {
                stagger_index,
                hex_side_length,
            } => Self::HexFlat {
                stagger_index,
                hex_side_length: canonical_f32_bits(hex_side_length),
            },
        }
    }
}

/// Disposable renderer state has no valid partial result after a failed update.
/// Detach it under the lock and release its allocations outside the critical section.
#[cfg(feature = "sprite-render")]
fn lock_or_reset<T: Default>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    loop {
        let mut guard = match mutex.lock() {
            Ok(guard) => return guard,
            Err(error) => error.into_inner(),
        };
        let retired = std::mem::take(&mut *guard);
        mutex.clear_poison();
        drop(guard);
        drop(retired);
    }
}

// build.rs consumes the shared shader directory through Cargo links metadata.
use nara_render_shaders as _;

#[cfg(feature = "animation")]
pub mod animation;
#[cfg(feature = "runtime")]
pub mod camera;
#[cfg(all(feature = "debug-draw", feature = "sprite-render"))]
pub mod debug_draw;
#[cfg(feature = "wgpu")]
pub mod gpu;
#[cfg(feature = "sprite-render")]
pub mod lighting;
#[cfg(feature = "material")]
pub mod material;
#[cfg(feature = "sprites")]
pub mod mesh2d;
#[cfg(all(feature = "wgpu", feature = "sprite-render"))]
mod msaa_plan;
#[cfg(feature = "sprites")]
pub mod particles;
#[cfg(feature = "sprites")]
pub mod spline_terrain;
#[cfg(feature = "sprites")]
pub mod sprite;
#[cfg(feature = "sprite-render")]
pub mod sprite_render;
#[cfg(feature = "sprite-render")]
pub use sprite_render::ExtractSpritesWithoutViews;
#[cfg(feature = "tiles")]
pub mod tilemap;
#[cfg(feature = "sprite-render")]
pub mod trail;
#[cfg(feature = "sprites")]
pub mod water2d;
#[cfg(feature = "sprites")]
pub use water2d::{Water2dPlugin, Water2dSet, WaterSplash2d, WaterSurface2d, WaterSurface2dState};

#[cfg(feature = "runtime")]
pub use camera::{Camera, FLAT_VIEW_PLUGIN_ID, FlatViewPlugin, FlatViewSet, PreparedFlatViews};
#[cfg(all(feature = "sprite-render", feature = "wgpu"))]
pub use gpu::GpuParticlePlayback;
#[cfg(all(feature = "wgpu", feature = "sprite-render"))]
pub use lighting::{Gi2dBudget, Gi2dDiagnostics, Gi2dViewDiagnostics};
pub use nara_render_data::{
    Aabb2d, BackBufferCopy2d, BackBufferSprite2d, Bone2d, CanvasBlendMode2d, CanvasGroup2d,
    ClipMask2d, DirectionalLight2d, Emissive2d, FontAtlas2d, Gi2dFallbackReason,
    Gi2dResolutionScale, Gi2dSettings, Gi2dSolver, Gi2dStatus, Gi2dViewStatus, GlyphMetrics2d,
    GpuParticleEmitter2d, GpuParticleSpawnShape2d, LightBlendMode2d, LightInfluence2d,
    LightMaskChannel2d, LightOccluderOptions2d, LightReceiver2d, LightSurface2d,
    LightTransmittance2d, LightZRange2d, LightingRaster2d, LightingSnap2d, LocalLightOptics2d,
    MAX_GPU_PARTICLES_PER_EMITTER_2D, MeshSkin2d, Msaa2d, MultiMesh2d, MultiMesh2dInstance,
    MultiMesh2dInstances, MultiMesh2dInstancesError, Pickable2d, PositionedGlyph2d, RenderLayers,
    SelfShadow2d, Skeleton2d, SkeletonEntity2d, SkinWeight2d, SpriteMask2d, SpriteMaskMode,
    SpriteMaskReceiver2d, Text2d, Text2dAlign, Text2dAnchor, Text2dDirection, TextLayout2d,
    TilemapOccluderSource2d, Trail2d, layout_text_2d, layout_text_2d_with_fallbacks,
};
#[cfg(feature = "sprite-render")]
pub use trail::{Trail2dRamps, Trail2dState};

/// Cameras, drawing components, assets, and plugins for ordinary 2D rendering.
pub mod prelude {
    #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
    pub use crate::GpuParticlePlayback;
    #[cfg(feature = "animation")]
    pub use crate::animation::{
        Clip, Frame, PlaybackMode, SpriteAnimation2dProjectionPlugin, SpriteAnimationClock,
        SpriteAnimationEvent, SpriteAnimationPlugin, SpriteAnimationSet, SpriteAnimator,
        SpriteFrameState,
    };
    #[cfg(feature = "runtime")]
    pub use crate::camera::{Camera, FlatViewPlugin, ParallaxLayer2d};
    #[cfg(any(feature = "sprites", feature = "tiles"))]
    pub use crate::material::SpriteMaterial;
    #[cfg(feature = "material")]
    pub use crate::material::{Material2dAsset, prelude::*};
    #[cfg(all(feature = "sprites", feature = "image-runtime"))]
    pub use crate::mesh2d::Mesh2dSourceHydrationPlugin;
    #[cfg(feature = "sprite-source-hydration")]
    pub use crate::sprite::SpriteSourceHydrationPlugin;
    #[cfg(feature = "tilemap-source-hydration")]
    pub use crate::tilemap::TilemapSourceHydrationPlugin;
    #[cfg(feature = "tiles")]
    pub use crate::tilemap::{
        TileAnimation, TileAnimationClock, TileAnimationError, TileAnimationFrame,
        TileAnimationStats, TileAnimationTable, TileAtlasLayout, TileAutotileRule, TileCell,
        TileCoord, TileDefinition, TileIndex, TileLayer, TileNeighborMatch, TileRect, TileRotation,
        TileRuleCandidate, TileRuleNeighbors, TileSet, TileSetAsset, TileTerrain, TileTerrainId,
        Tilemap, TilemapDirtyRegion, TilemapMutationLog, TilemapSyncRevisions,
    };
    pub use crate::{
        BackBufferCopy2d, BackBufferSprite2d, Bone2d, CanvasBlendMode2d, CanvasGroup2d, ClipMask2d,
        DirectionalLight2d, Emissive2d, GpuParticleEmitter2d, GpuParticleSpawnShape2d,
        LightBlendMode2d, LightInfluence2d, LightMaskChannel2d, LightOccluderOptions2d,
        LightReceiver2d, LightSurface2d, LightTransmittance2d, LightZRange2d, LightingRaster2d,
        LightingSnap2d, LocalLightOptics2d, MeshSkin2d, Msaa2d, MultiMesh2d, MultiMesh2dInstance,
        MultiMesh2dInstances, Pickable2d, RenderLayers, SelfShadow2d, Skeleton2d, SkeletonEntity2d,
        SkinWeight2d, SpriteMask2d, SpriteMaskMode, SpriteMaskReceiver2d, TilemapOccluderSource2d,
        Trail2d,
    };
    #[cfg(all(feature = "wgpu", feature = "sprite-render"))]
    pub use crate::{Gi2dBudget, Gi2dDiagnostics, Gi2dViewDiagnostics};
    pub use crate::{
        Gi2dFallbackReason, Gi2dResolutionScale, Gi2dSettings, Gi2dSolver, Gi2dStatus,
        Gi2dViewStatus,
    };
    #[cfg(feature = "sprite-render")]
    pub use crate::{
        Trail2dRamps, Trail2dState,
        lighting::{
            LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, LightingDefaults2d,
            PointLight2d, SpotLight2d, TilemapOccluder2d, Unlit2d,
        },
        sprite_render::{ExtractSpritesWithoutViews, SpriteRenderPlugin, SpriteRenderStats},
    };
    #[cfg(feature = "sprites")]
    pub use crate::{
        Water2dPlugin, Water2dSet, WaterSplash2d, WaterSurface2d, WaterSurface2dState,
        mesh2d::{
            CacheStats, CachedPath2d, Mesh2d, Mesh2dAsset, Mesh2dError, Mesh2dMaterialError,
            Mesh2dMaterialExtension, Mesh2dPlugin, Mesh2dSource, Mesh2dVertex, PathStyle2d,
            VectorShape2d, VectorShapeError, WebGpuFallbackPolicy,
        },
        particles::{
            EmissionShape2d, Particle2dLimits, Particle2dPreview, Particle2dPreviewBudgetReport,
            Particle2dTier, ParticleClock2d, ParticleColorRamp2d, ParticleColorStop2d,
            ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterState2d, ParticlePlugin,
            ParticleRange2d, ParticleSizeRamp2d, ParticleSizeStop2d, evaluate_particle2d_budget,
        },
        spline_terrain::*,
        sprite::{NineSlice, Sprite, SpriteScaleMode},
    };
    #[cfg(feature = "image")]
    pub use nara_render_core::image::ImageAsset;
    pub use nara_render_data::{
        AlphaMode, FontAtlas2d, GlyphMetrics2d, SpriteAnchor, Text2d, Text2dAlign, Text2dAnchor,
        Text2dDirection, TextureRegion, layout_text_2d, layout_text_2d_with_fallbacks,
    };
}

#[cfg(feature = "runtime")]
fn finite_xy_affine(global: &nara_scene::spatial::GlobalTransform) -> Option<nara_core::Affine2> {
    let (origin, x_axis, y_axis, _) = global.affine_2d_axes();
    (origin.is_finite() && x_axis.is_finite() && y_axis.is_finite())
        .then(|| nara_core::Affine2::from_cols(x_axis, y_axis, origin))
}

#[cfg(feature = "runtime")]
fn xy_has_area(affine: nara_core::Affine2) -> bool {
    let basis = affine.matrix2;
    let area = basis.x_axis.as_dvec2().perp_dot(basis.y_axis.as_dvec2());
    area.is_finite() && area != 0.0
}

#[cfg(feature = "runtime")]
fn projected_affine(global: &nara_scene::spatial::GlobalTransform) -> Option<nara_core::Affine2> {
    finite_xy_affine(global).filter(|&affine| xy_has_area(affine))
}

#[cfg(feature = "sprites")]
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
#[cfg(any(feature = "wgpu", feature = "material"))]
pub(crate) mod shader;

/// Procedural assets without a loader are immediately usable. Managed slots
/// must still hold the exact typed revision published by the loader.
#[cfg(any(feature = "sprites", feature = "tiles"))]
fn published_asset<'a, T: nara_asset::Asset>(
    assets: &'a nara_asset::Assets<T>,
    states: Option<&nara_asset::AssetStates>,
    handle: nara_asset::Handle<T>,
) -> Option<&'a T> {
    if let Some(state) = states.and_then(|s| s.state(handle.id())) {
        state.published_value_for::<T>(Some(assets.slot_revision(handle)))?;
    }
    assets.get(handle)
}
