//! Indexed triangle meshes for the 2D renderer.

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{ASSET_PLUGIN_ID, AssetAppExt, Handle};
pub use nara_core::Affine2;
use nara_core::Color;
use nara_ecs::Component;
use nara_scene::spatial::{GlobalTransform2d, Transform2d};

pub use nara_render_data::mesh2d::{
    Mesh2dAsset, Mesh2dError, Mesh2dLoader, Mesh2dSource, Mesh2dVertex,
};
use nara_render_data::{AlphaMode, TextureRef};
pub use nara_render_data::{Bone2d, MeshSkin2d, Skeleton2d, SkeletonEntity2d, SkinWeight2d};

mod cached;
pub use cached::{
    CacheStats, CachedPolygon2d, CachedPolyline2d, CachedShape2d, PolylineJoin2d, PolylineStyle2d,
};

#[cfg(all(feature = "sprite-render", feature = "wgpu"))]
pub(crate) mod extract;
pub(crate) mod geometry_hit;
mod material;
pub use material::{
    Mesh2dMaterial, Mesh2dMaterialError, Mesh2dMaterialExtension, WebGpuFallbackPolicy,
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
#[require(Transform2d)]
pub struct Mesh2d {
    pub mesh: Handle<Mesh2dAsset>,
    pub texture: Option<TextureRef>,
    pub tint: Color,
    pub alpha_mode: AlphaMode,
    /// Primary painter order before the world Z and `z_order` offset.
    pub layer: i32,
    /// Added to the entity's world Z for painter ordering.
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
    pub fn into_material_bundle(self, material: Mesh2dMaterial) -> (Self, Mesh2dMaterial) {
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

    pub fn painter_order(&self, global: &GlobalTransform2d) -> Option<crate::sprite::PainterOrder> {
        let z = global.z() + self.z_order;
        z.is_finite().then_some(crate::sprite::PainterOrder {
            layer: self.layer,
            z,
            sort_key: 0,
            sort_y: 0.0,
        })
    }

    pub(crate) const fn tint_channels(&self) -> [f32; 4] {
        [self.tint.r, self.tint.g, self.tint.b, self.tint.a]
    }

    pub fn tint_is_finite(&self) -> bool {
        self.tint_channels().iter().all(|value| value.is_finite())
    }
}

pub const MESH_2D_PLUGIN_ID: PluginId = PluginId::new("nara.mesh-2d");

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
        app.register_asset_loader(Mesh2dLoader)?;
        #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
        extract::install(app)?;
        Ok(())
    }
}
