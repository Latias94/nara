//! Code-first sprites and texture regions.

use std::cmp::Ordering;

// Bevy derives resolve this path; Nara's ECS facade remains the actual dependency.
use crate::material::{AlphaMode, SamplerDescriptor};
use nara_asset::Handle;
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_render_core::image::ImageAsset;
use nara_scene::spatial::{GlobalRenderOrder2d, Transform};

pub use crate::material::SpriteMaterial;

#[cfg(feature = "sprite-source-hydration")]
mod hydration;
#[cfg(feature = "sprite-source-hydration")]
pub use hydration::{
    SPRITE_SOURCE_HYDRATION_PLUGIN_DECLARATION, SPRITE_SOURCE_HYDRATION_PLUGIN_ID,
    SpriteSourceHydrationPlugin, SpriteSourceHydrationSet,
};
#[cfg(feature = "sprite-source-hydration")]
mod property_animation;
#[cfg(feature = "sprite-source-hydration")]
pub use property_animation::SpritePropertyAnimationPlugin;
mod visual;
#[cfg(feature = "sprite-render")]
pub(crate) use visual::SliceAxis;
pub use visual::{NineSlice, SpriteScaleMode};

pub use nara_render_data::{SpriteAnchor, TextureRegion};

#[derive(Debug, Clone, PartialEq, Component)]
#[require(Transform)]
pub struct Sprite {
    pub material: SpriteMaterial,
    /// Linear tangent-space normal texture using the sprite's UVs, with green pointing up.
    /// Fallback used only when LightSurface2d has no normal map. Its map wins even while loading.
    pub normal_map: Option<Handle<ImageAsset>>,
    /// Strength of tangent-space X and Y relief. Defaults to 1.0.
    pub normal_scale: f32,
    pub texture_region: Option<TextureRegion>,
    /// Active animation frame. The authored size always refers to the untrimmed canvas.
    pub frame_layout: Option<std::sync::Arc<nara_sprite_anim::FrameLayout>>,
    pub size: Vec2,
    pub anchor: SpriteAnchor,
    /// Mirrors the texture from left to right.
    pub flip_x: bool,
    /// Mirrors the texture from top to bottom.
    pub flip_y: bool,
    pub scale_mode: SpriteScaleMode,
    pub layer: i32,
    /// Explicit sort group within a layer. Y sorting never crosses this key.
    pub sort_key: i32,
    /// Share the parent's layer, sort group and Y anchor while keeping this sprite's depth.
    pub inherit_sort: bool,
    /// Local point used for descending world-Y order within the sort group.
    /// `None` participates at world Y = 0 and keeps authored order with equal anchors.
    pub y_sort_anchor: Option<Vec2>,
}

impl Sprite {
    /// Reports a conflicting assignment. The light surface owns the map until cleared.
    pub fn normal_map_shadowed(&self, surface: &nara_render_data::LightSurface2d) -> bool {
        self.normal_map.is_some() && surface.normal_map.is_some()
    }
    #[cfg(feature = "sprite-render")]
    pub(crate) fn inherited_normal_map(&self, surface_has_map: bool) -> Option<Handle<ImageAsset>> {
        self.normal_map.filter(|_| !surface_has_map)
    }
}
impl Default for Sprite {
    fn default() -> Self {
        Self {
            material: SpriteMaterial::default(),
            normal_map: None,
            normal_scale: 1.0,
            texture_region: None,
            frame_layout: None,
            size: Vec2::ONE,
            anchor: SpriteAnchor::CENTER,
            flip_x: false,
            flip_y: false,
            scale_mode: SpriteScaleMode::Stretch,
            layer: 0,
            sort_key: 0,
            inherit_sort: false,
            y_sort_anchor: None,
        }
    }
}

impl Sprite {
    /// Shared layout conversion for the editor preview and scene hydration.
    pub fn apply_source_layout(&mut self, source: &nara_scene::components::SpriteSource) {
        self.anchor.normalized = source.anchor.unwrap_or_default();
        self.sort_key = source.sort_group.unwrap_or_default();
        self.inherit_sort = source.sort_group.is_some() && source.y_sort_offset.is_none();
        self.y_sort_anchor = source.y_sort_offset.map(|y| Vec2::new(0.0, y));
        self.texture_region = Self::source_region(source);
    }

    pub(crate) fn source_region(
        source: &nara_scene::components::SpriteSource,
    ) -> Option<TextureRegion> {
        source
            .source_rect
            .map(|r| TextureRegion::new(Vec2::new(r.x, r.y), Vec2::new(r.z, r.w)))
    }

    /// Finishes the builder with a render-layer component for spawning the entity.
    #[must_use]
    pub fn into_layered_bundle(self, layers: crate::RenderLayers) -> (Self, crate::RenderLayers) {
        (self, layers)
    }
    #[must_use]
    pub const fn with_size(self, size: Vec2) -> Self {
        self.rect(size)
    }

    /// Sets the full sprite size in local scene units.
    #[must_use]
    pub const fn rect(mut self, size: Vec2) -> Self {
        self.size = size;
        self
    }

    #[must_use]
    pub fn from_color(size: Vec2, color: Color) -> Self {
        Self {
            material: SpriteMaterial::from_color(color),
            size,
            ..Self::default()
        }
    }

    /// Creates a centered sprite that maps the whole image to `size` scene units.
    #[must_use]
    pub fn from_image(texture: impl Into<nara_asset::TextureRef>, size: Vec2) -> Self {
        Self {
            material: SpriteMaterial::from_image(texture),
            size,
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn with_normal_map(mut self, normal_map: Handle<ImageAsset>) -> Self {
        self.normal_map = Some(normal_map);
        self
    }

    #[must_use]
    pub fn with_normal_scale(mut self, normal_scale: f32) -> Self {
        self.normal_scale = sanitize_normal_scale(normal_scale);
        self
    }

    #[must_use]
    pub fn with_texture_region(mut self, region: TextureRegion) -> Self {
        self.texture_region = Some(region);
        self
    }

    #[must_use]
    pub const fn with_flip(mut self, flip_x: bool, flip_y: bool) -> Self {
        self.flip_x = flip_x;
        self.flip_y = flip_y;
        self
    }

    #[must_use]
    pub const fn with_flip_x(mut self, flip_x: bool) -> Self {
        self.flip_x = flip_x;
        self
    }

    #[must_use]
    pub const fn with_flip_y(mut self, flip_y: bool) -> Self {
        self.flip_y = flip_y;
        self
    }

    #[must_use]
    pub const fn with_anchor(mut self, anchor: SpriteAnchor) -> Self {
        self.anchor = anchor;
        self
    }

    #[must_use]
    pub const fn with_scale_mode(mut self, scale_mode: SpriteScaleMode) -> Self {
        self.scale_mode = scale_mode;
        self
    }

    #[must_use]
    pub const fn with_sampler(mut self, sampler: SamplerDescriptor) -> Self {
        self.material.sampler = sampler;
        self
    }

    #[must_use]
    pub const fn with_alpha_mode(mut self, alpha_mode: AlphaMode) -> Self {
        self.material.alpha_mode = alpha_mode;
        self
    }

    #[must_use]
    pub const fn with_tint(mut self, tint: Color) -> Self {
        self.material.tint = tint;
        self
    }

    #[must_use]
    pub fn with_layer(mut self, layer: i32) -> Self {
        self.layer = layer;
        self
    }

    #[must_use]
    pub fn with_sort_key(mut self, sort_key: i32) -> Self {
        self.sort_key = sort_key;
        self
    }

    #[must_use]
    pub fn with_y_sort_anchor(mut self, anchor: Vec2) -> Self {
        self.y_sort_anchor = Some(anchor);
        self
    }

    pub fn local_center(&self) -> Vec2 {
        let Some(layout) = &self.frame_layout else {
            return -self.anchor.normalized * self.size;
        };
        let [x, y] = layout.sprite_source_offset;
        let center = Vec2::new(x as f32, y as f32) + layout.extent() * 0.5;
        layout.local_point(
            center,
            self.size,
            self.anchor.normalized,
            self.flip_x,
            self.flip_y,
        )
    }

    #[must_use]
    pub fn visible_size(&self) -> Vec2 {
        self.frame_layout.as_ref().map_or(self.size, |layout| {
            layout.extent() * (self.size / layout.canvas())
        })
    }

    /// Local socket position after trim compensation and texture mirroring.
    #[must_use]
    pub fn socket(&self, name: &str) -> Option<Vec2> {
        let layout = self.frame_layout.as_ref()?;
        let point = Vec2::from_array(*layout.sockets.get(name)?);
        Some(layout.local_point(
            point,
            self.size,
            self.anchor.normalized,
            self.flip_x,
            self.flip_y,
        ))
    }
}

pub(crate) fn sanitize_normal_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.max(0.0)
    } else {
        1.0
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct PainterOrder {
    pub layer: i32,
    /// Resolved painter depth, including the draw's local bias.
    pub z: f32,
    pub sort_key: i32,
    pub sort_y: f32,
}

impl PainterOrder {
    pub(crate) fn resolve(
        self,
        scene: GlobalRenderOrder2d,
        affine: nara_core::Affine2,
    ) -> Option<Self> {
        let z = (scene.sub_order + self.z) + 0.0;
        let sort_y = projected_sort_offset(scene, affine)
            .map_or(self.sort_y, |offset| affine.translation.y + offset)
            + 0.0;
        (z.is_finite() && sort_y.is_finite()).then_some(Self {
            layer: self.layer.saturating_add(scene.layer),
            z,
            sort_key: scene.sort_group.unwrap_or(self.sort_key),
            sort_y,
        })
    }

    pub fn compare(&self, other: &Self) -> Ordering {
        self.layer
            .cmp(&other.layer)
            .then_with(|| (self.z + 0.0).total_cmp(&(other.z + 0.0)))
            .then_with(|| self.sort_key.cmp(&other.sort_key))
            .then_with(|| compare_world_sort_y(self.sort_y, other.sort_y))
    }

    #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
    pub(crate) fn for_view(mut self, offset: Option<f32>, origin: Option<Vec2>) -> Option<Self> {
        if let (Some(offset), Some(origin)) = (offset, origin) {
            self.sort_y = (origin.y + offset) + 0.0;
        }
        self.sort_y.is_finite().then_some(self)
    }
}

pub(crate) fn projected_sort_offset(
    scene: GlobalRenderOrder2d,
    affine: nara_core::Affine2,
) -> Option<f32> {
    scene
        .y_sort_offset
        .map(|offset| affine.matrix2.y_axis.y * offset)
}

pub(crate) fn compare_world_sort_y(left: f32, right: f32) -> Ordering {
    let left = if left == 0.0 { 0.0 } else { left };
    let right = if right == 0.0 { 0.0 } else { right };
    right.total_cmp(&left)
}

#[cfg(feature = "sprite-render")]
pub(crate) use hierarchy::RenderOrderScene;
mod hierarchy;
#[cfg(all(feature = "wgpu", feature = "sprite-render"))]
pub(crate) use hierarchy::SiblingIndices;
pub use hierarchy::painter_hierarchy_root;
