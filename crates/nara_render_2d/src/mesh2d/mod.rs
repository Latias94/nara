//! Indexed triangle meshes for the 2D renderer.

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{ASSET_PLUGIN_ID, AssetAppExt, Handle};
pub use nara_core::Affine2;
use nara_core::Color;
use nara_ecs::{Component, Entity, World};
use nara_scene::spatial::{
    GlobalRenderOrder2d, GlobalTransform, RenderOrder2d, Transform, effective_sub_order_2d,
};

pub use nara_render_data::mesh2d::{
    Mesh2dAsset, Mesh2dError, Mesh2dLoader, Mesh2dSource, Mesh2dVertex,
};
use nara_render_data::{AlphaMode, TextureRef};
pub use nara_render_data::{Bone2d, MeshSkin2d, Skeleton2d, SkeletonEntity2d, SkinWeight2d};

pub use nara_render_data::dynamic_mesh2d::*;
mod cached;
#[cfg(all(feature = "sprite-render", feature = "wgpu"))]
pub(crate) mod dynamic;
pub use cached::{CacheStats, CachedPath2d, PathStyle2d, VectorShape2d, VectorShapeError};

#[cfg(all(feature = "sprite-render", feature = "wgpu"))]
pub(crate) mod extract;
pub(crate) mod geometry_hit;
pub use crate::material::{
    Mesh2dMaterialError, Mesh2dMaterialExtension, ShaderMaterial2d, WebGpuFallbackPolicy,
};
#[cfg(feature = "image-runtime")]
pub(crate) mod hydration;
pub use geometry_hit::mesh_contains_point;
pub mod skin;
#[cfg(feature = "image-runtime")]
pub use hydration::{
    MESH_2D_SOURCE_HYDRATION_PLUGIN_ID, Mesh2dSourceHydrationPlugin, Mesh2dSourceHydrationSet,
};

/// An indexed mesh instance. Add `Mesh2dSourceHydrationPlugin` for authored scenes when
/// `image-runtime` is enabled.
#[derive(Debug, Clone, PartialEq, Component)]
#[require(Transform)]
pub struct Mesh2d {
    pub mesh: Handle<Mesh2dAsset>,
    pub texture: Option<TextureRef>,
    pub tint: Color,
    pub alpha_mode: AlphaMode,
    /// Draw layer added to the entity's render-order layer.
    pub layer: i32,
    /// Local bias added to the entity's inherited painter depth.
    pub z_order: f32,
}

impl Mesh2d {
    /// Register procedural geometry once. For later revisions, replace the asset at
    /// the returned mesh handle so entity bindings and picking stay in sync.
    pub fn from_geometry(
        assets: &mut nara_asset::Assets<Mesh2dAsset>,
        geometry: Mesh2dAsset,
    ) -> Result<Self, nara_asset::AssetError> {
        let handle = nara_asset::allocate_anonymous_handle()?;
        assets.insert(handle, geometry);
        Ok(Self::new(handle))
    }

    #[must_use]
    pub const fn new(mesh: Handle<Mesh2dAsset>) -> Self {
        Self {
            mesh,
            texture: None,
            tint: Color::WHITE,
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
            layer: 0,
            z_order: 0.0,
        }
    }

    /// Spawn this bundle to attach the material without changing the shared mesh asset.
    #[must_use]
    pub fn into_material_bundle(self, material: ShaderMaterial2d) -> (Self, ShaderMaterial2d) {
        (self, material)
    }

    #[must_use]
    pub fn with_texture(mut self, texture: impl Into<TextureRef>) -> Self {
        self.texture = Some(texture.into());
        self
    }

    #[must_use]
    pub const fn with_tint(mut self, tint: Color) -> Self {
        self.tint = tint;
        self
    }

    #[must_use]
    pub const fn with_alpha_mode(mut self, alpha_mode: AlphaMode) -> Self {
        self.alpha_mode = alpha_mode;
        self
    }

    #[must_use]
    pub const fn with_layer(mut self, layer: i32) -> Self {
        self.layer = layer;
        self
    }

    #[must_use]
    pub const fn with_z_order(mut self, z_order: f32) -> Self {
        self.z_order = z_order;
        self
    }

    /// Resolves the same painter key used by mesh extraction for an entity.
    pub fn painter_order(
        &self,
        world: &World,
        entity: Entity,
    ) -> Option<crate::sprite::PainterOrder> {
        let affine = crate::projected_affine(world.get::<GlobalTransform>(entity)?)?;
        let order = world
            .get::<RenderOrder2d>(entity)
            .and_then(|_| world.get::<GlobalRenderOrder2d>(entity))
            .copied()
            .unwrap_or_else(|| GlobalRenderOrder2d {
                sub_order: effective_sub_order_2d(world, entity),
                ..Default::default()
            });
        self.resolve_order(affine, order)
    }

    pub(crate) fn resolve_order(
        &self,
        affine: Affine2,
        scene: GlobalRenderOrder2d,
    ) -> Option<crate::sprite::PainterOrder> {
        crate::sprite::PainterOrder {
            layer: self.layer,
            z: self.z_order,
            sort_key: 0,
            sort_y: 0.0,
        }
        .resolve(scene, affine)
    }

    pub(crate) const fn tint_channels(&self) -> [f32; 4] {
        [self.tint.r, self.tint.g, self.tint.b, self.tint.a]
    }

    pub fn tint_is_finite(&self) -> bool {
        self.tint_channels().iter().all(|value| value.is_finite())
    }
}

pub const MESH_2D_PLUGIN_ID: PluginId = PluginId::new("nara.mesh-2d");

/// Hydrates [`VectorShape2d`] meshes in `PostUpdate` between spatial restore and initial propagation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, nara_ecs::schedule::SystemSet)]
pub struct VectorShapeHydrationSet;

/// Installs the typed mesh loader and extracts draw instances for `SpriteRenderPlugin` when
/// `sprite-render` and `wgpu` are enabled.
#[derive(Debug, Clone, Copy, Default)]
pub struct Mesh2dPlugin;

impl Plugin for Mesh2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(MESH_2D_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[ASSET_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        use nara_ecs::IntoScheduleConfigs;
        app.register_asset_loader(Mesh2dLoader)?;
        app.add_systems(
            nara_app::CoreStage::PostUpdate,
            cached::hydrate
                .in_set(VectorShapeHydrationSet)
                .after(nara_scene::spatial::SpatialSet::Restore)
                .before(nara_scene::spatial::SpatialSet::SpatialPropagateInitial),
        )?;
        #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
        extract::install(app)?;
        Ok(())
    }
}
