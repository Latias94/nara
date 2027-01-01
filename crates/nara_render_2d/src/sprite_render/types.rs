use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use crate::material::{AlphaMode, SamplerDescriptor, ShaderMaterial2d};
use crate::sprite::{SpriteMaterial, TextureRegion};
use crate::tilemap::{DirtyTileChunk, TileCoord, TileIndex};
use crate::trail::{ProjectedTrailEnd, TrailVertex};
use nara_asset::{AssetHandleId, AssetProductRef, AssetServer, AssetSlot, Handle, TextureRef};
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, Resource};
use nara_render_core::image::{
    ImageAsset, ImageExtent, PreparedImageResource, PreparedImageSnapshot,
};
use nara_render_core::{RenderImage2d, RenderTarget, RenderViewId};
use nara_render_data::RenderLayers;

use super::tile_chunks::ExtractedTilemap;

/// Index into this immutable packet's atlas pages and per-draw coverage data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphDraw {
    pub(crate) page: usize,
    pub(crate) crisp: bool,
    pub(crate) shading: Option<GlyphShading>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct GlyphShading {
    pub channel: u8,
    pub range_q6: u16,
    pub srgb: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractedSpriteKind {
    Glyph(GlyphDraw),
    Sprite,
    TilemapCell { coord: TileCoord, tile: TileIndex },
    Trail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpriteBatchKind {
    Tilemap,
    Sprite,
    Trail,
}

impl SpriteBatchKind {
    #[must_use]
    pub const fn from_extracted(kind: ExtractedSpriteKind) -> Self {
        match kind {
            ExtractedSpriteKind::Sprite | ExtractedSpriteKind::Glyph(_) => Self::Sprite,
            ExtractedSpriteKind::TilemapCell { .. } => Self::Tilemap,
            ExtractedSpriteKind::Trail => Self::Trail,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedSprite {
    pub entity: Entity,
    pub layers: RenderLayers,
    pub unlit: bool,
    pub source_order: u64,
    pub kind: ExtractedSpriteKind,
    pub material: SpriteMaterial,
    pub normal_map: Option<Handle<ImageAsset>>,
    pub material_extension: Option<Arc<PreparedMaterial2d>>,
    pub texture_region: TextureUvRect,
    pub world_center: Vec2,
    pub world_x_axis: Vec2,
    pub world_y_axis: Vec2,
    pub color: Color,
    pub layer: i32,
    /// Frozen painter depth: inherited sub-order plus the draw's local bias.
    pub world_z: f32,
    pub sort_key: i32,
    pub world_sort_y: f32,
    pub(crate) center_from_entity: Option<Vec2>,
    pub(crate) parallax_anchor: Option<crate::particles::ParallaxAnchor2d>,
    pub(crate) sort_y_from_entity: Option<(Entity, f32)>,
    pub(crate) pickable: bool,
    pub(crate) trail: Option<[TrailVertex; 2]>,
    pub(super) normal: [f32; 4],
    pub(super) slice_uv: Option<super::extract::SliceUv>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextureUvRect {
    /// UV at the quad's local top-left corner.
    pub min: Vec2,
    /// Signed UV span. A zero span samples a single coordinate along that axis.
    pub size: Vec2,
}

impl TextureUvRect {
    pub const FULL: Self = Self {
        min: Vec2::ZERO,
        size: Vec2::ONE,
    };

    #[must_use]
    pub const fn new(min: Vec2, size: Vec2) -> Self {
        Self { min, size }
    }

    #[must_use]
    pub fn from_texture_region(region: TextureRegion) -> Self {
        if region.is_valid_uv() {
            Self::new(region.min, region.size)
        } else {
            // Keep invalid authored regions invalid when signed or collapsed spans are allowed.
            Self::new(Vec2::splat(-1.0), Vec2::ZERO)
        }
    }

    #[must_use]
    pub(super) fn flipped(mut self, flip_x: bool, flip_y: bool) -> Self {
        if flip_x {
            self.min.x += self.size.x;
            self.size.x = -self.size.x;
        }
        if flip_y {
            self.min.y += self.size.y;
            self.size.y = -self.size.y;
        }
        self
    }

    #[must_use]
    pub fn max(self) -> Vec2 {
        self.min.max(self.min + self.size)
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        let end = self.min + self.size;
        self.min.is_finite()
            && self.size.is_finite()
            && self.min.min(end).cmpge(Vec2::ZERO).all()
            && self.min.max(end).cmple(Vec2::ONE).all()
    }
}

/// An immutable frame snapshot. Clones retain the captured geometry and image versions.
#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct ExtractedSprites {
    pub(super) snapshot: Arc<SpriteSnapshot>,
}

impl ExtractedSprites {
    // Swap a completed frame into place. Never clone the old frame just to clear it.
    pub(super) fn publish(&mut self, next: &mut SpriteSnapshot) {
        if let Some(previous) = Arc::get_mut(&mut self.snapshot) {
            std::mem::swap(previous, next);
            next.clear();
        } else {
            self.snapshot = Arc::new(std::mem::take(next));
        }
    }

    #[cfg(test)]
    pub(super) fn push(&mut self, sprite: ExtractedSprite) {
        Arc::make_mut(&mut self.snapshot).push(sprite);
    }

    #[cfg(test)]
    pub(super) fn tilemaps(&self) -> &[ExtractedTilemap] {
        self.snapshot.tilemaps()
    }

    /// Materializes the authored extraction order for inspection. Queue traverses chunks directly.
    #[must_use]
    pub fn as_slice(&self) -> &[ExtractedSprite] {
        self.snapshot.as_slice()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.snapshot.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct SpriteSnapshot {
    pub(super) glyphs: super::extract::GlyphFrame,
    sprites: Vec<ExtractedSprite>,
    pub(super) surfaces: Arc<HashMap<Entity, super::surface::CapturedSurface2d>>,
    pub(super) tilemap_surfaces: Arc<HashMap<Entity, super::surface::CapturedSurface2d>>,
    needs_texture_checks: bool,
    tilemaps: Vec<ExtractedTilemap>,
    tile_cells: usize,
    images: HashMap<AssetHandleId, Option<PreparedImageSnapshot>>,
    products: HashMap<AssetProductRef, Option<Handle<ImageAsset>>>,
    flattened: OnceLock<Arc<[ExtractedSprite]>>,
}

impl PartialEq for SpriteSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.sprites == other.sprites
            && self.surfaces == other.surfaces
            && self.tilemap_surfaces == other.tilemap_surfaces
            && self.tilemaps == other.tilemaps
            && self.images == other.images
            && self.products == other.products
    }
}

impl SpriteSnapshot {
    pub(super) fn push(&mut self, sprite: ExtractedSprite) {
        self.flattened.take();
        self.needs_texture_checks |=
            sprite.material.texture.is_some() || sprite.texture_region != TextureUvRect::FULL;
        self.sprites.push(sprite);
    }

    pub(super) fn push_tilemap(&mut self, map: ExtractedTilemap) {
        if map.chunks.cell_count > 0 {
            self.flattened.take();
            self.tile_cells += map.chunks.cell_count;
            self.tilemaps.push(map);
        }
    }

    pub(super) fn clear(&mut self) {
        self.needs_texture_checks = false;
        self.sprites.clear();
        self.glyphs.clear();
        if let Some(surfaces) = Arc::get_mut(&mut self.surfaces) {
            surfaces.clear();
        } else if !self.surfaces.is_empty() {
            self.surfaces = Arc::default();
        }
        if let Some(tilemap_surfaces) = Arc::get_mut(&mut self.tilemap_surfaces) {
            tilemap_surfaces.clear();
        } else if !self.tilemap_surfaces.is_empty() {
            self.tilemap_surfaces = Arc::default();
        }
        self.tilemaps.clear();
        self.tile_cells = 0;
        self.images.clear();
        self.products.clear();
        self.flattened.take();
    }

    pub(super) fn pin_image(
        &mut self,
        handle: Handle<ImageAsset>,
        capture: impl FnOnce(Handle<ImageAsset>) -> Option<PreparedImageSnapshot>,
    ) -> Option<&PreparedImageSnapshot> {
        self.images
            .entry(handle.id())
            .or_insert_with(|| capture(handle))
            .as_ref()
    }

    pub(super) fn image(&self, handle: Handle<ImageAsset>) -> Option<&PreparedImageSnapshot> {
        self.images.get(&handle.id())?.as_ref()
    }

    pub(super) fn pin_texture_extent(
        &mut self,
        texture: &TextureRef,
        server: Option<&AssetServer>,
        capture: impl FnOnce(Handle<ImageAsset>) -> Option<PreparedImageSnapshot>,
    ) -> Option<ImageExtent> {
        let handle = match texture {
            TextureRef::Image(AssetSlot::Handle(handle)) => *handle,
            TextureRef::Image(AssetSlot::Product(product)) => {
                (*self
                    .products
                    .entry(*product)
                    .or_insert_with(|| server?.get_product_handle(*product)))?
            }
            TextureRef::Image(AssetSlot::Inline(image)) => return Some(image.extent()),
            TextureRef::RenderTarget(_) => return None,
        };
        Some(self.pin_image(handle, capture)?.resource().extent())
    }

    pub(super) fn pin_texture(
        &mut self,
        texture: &TextureRef,
        server: Option<&AssetServer>,
        capture: impl FnOnce(Handle<ImageAsset>) -> Option<PreparedImageSnapshot>,
    ) -> Option<PreparedTexture2d> {
        self.pin_texture_extent(texture, server, capture);
        self.texture(texture)
    }

    pub(super) fn texture_ready(&self, texture: &TextureRef) -> bool {
        match texture {
            TextureRef::Image(AssetSlot::Handle(handle)) => self.image(*handle).is_some(),
            TextureRef::Image(AssetSlot::Product(product)) => self
                .products
                .get(product)
                .and_then(|handle| self.image((*handle)?))
                .is_some(),
            TextureRef::Image(AssetSlot::Inline(_)) | TextureRef::RenderTarget(_) => true,
        }
    }

    pub(super) fn texture(&self, texture: &TextureRef) -> Option<PreparedTexture2d> {
        Some(match texture {
            TextureRef::Image(AssetSlot::Inline(image)) => {
                PreparedTexture2d::Inline(PreparedImageResource::from_image(image))
            }
            TextureRef::Image(AssetSlot::Handle(handle)) => {
                PreparedTexture2d::Image(self.image(*handle)?.clone())
            }
            TextureRef::Image(AssetSlot::Product(product)) => PreparedTexture2d::Product(
                *product,
                self.image((*self.products.get(product)?)?)?.clone(),
            ),
            TextureRef::RenderTarget(target) => PreparedTexture2d::RenderTarget(*target),
        })
    }

    // Untextured, full-UV sprites cannot contribute any queue diagnostics.
    pub(super) fn sprites_for_queue(&self, has_views: bool) -> &[ExtractedSprite] {
        if !has_views && !self.needs_texture_checks {
            return &[];
        }
        &self.sprites
    }

    pub(super) fn tilemaps(&self) -> &[ExtractedTilemap] {
        &self.tilemaps
    }

    fn as_slice(&self) -> &[ExtractedSprite] {
        if self.tilemaps.is_empty() {
            return &self.sprites;
        }
        self.flattened.get_or_init(|| {
            let mut sprites = Vec::with_capacity(self.len());
            sprites.extend_from_slice(&self.sprites);
            for map in &self.tilemaps {
                for chunk in map.chunks.entries.values() {
                    sprites.extend(
                        (0..chunk.data.geometry.len()).map(|index| map.sprite(chunk, index)),
                    );
                }
            }
            sprites.sort_unstable_by_key(|sprite| sprite.source_order);
            sprites.into()
        })
    }

    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.sprites.len() + self.tile_cells
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpriteInstance {
    pub center: Vec2,
    pub x_axis: Vec2,
    pub y_axis: Vec2,
    pub color: Color,
    pub uv: TextureUvRect,
    /// World-space unit tangent XY, bitangent handedness, and normal scale.
    pub(crate) normal: [f32; 4],
    pub(crate) trail_end: Option<ProjectedTrailEnd>,
    pub(super) slice_uv: Option<super::extract::SliceUv>,
}

impl SpriteInstance {
    pub(super) const DEFAULT_NORMAL: [f32; 4] = [1.0, 0.0, 1.0, 1.0];

    #[cfg(feature = "wgpu")]
    pub(crate) fn retarget_slice_uv(&mut self, extent: nara_render_core::image::ImageExtent) {
        if let Some(slice) = self.slice_uv {
            self.uv = slice.region(extent);
        }
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn normal_region(&self) -> TextureUvRect {
        self.slice_uv.map_or(self.uv, |slice| slice.uv)
    }

    pub(super) fn vertex_bits(self) -> [u32; 18] {
        [
            self.center.x,
            self.center.y,
            self.x_axis.x,
            self.x_axis.y,
            self.y_axis.x,
            self.y_axis.y,
            self.color.r,
            self.color.g,
            self.color.b,
            self.color.a,
            self.uv.min.x,
            self.uv.min.y,
            self.uv.size.x,
            self.uv.size.y,
            self.normal[0],
            self.normal[1],
            self.normal[2],
            self.normal[3],
        ]
        .map(f32::to_bits)
    }

    #[must_use]
    pub const fn axis_aligned(center: Vec2, half_size: Vec2, color: Color) -> Self {
        Self {
            center,
            x_axis: Vec2::new(half_size.x, 0.0),
            y_axis: Vec2::new(0.0, half_size.y),
            color,
            uv: TextureUvRect::FULL,
            normal: Self::DEFAULT_NORMAL,
            trail_end: None,
            slice_uv: None,
        }
    }

    #[must_use]
    pub fn half_size(self) -> Vec2 {
        Vec2::new(self.x_axis.length(), self.y_axis.length())
    }
}

/// The optional normal map captured for a sprite draw.
#[derive(Debug, Clone, PartialEq)]
pub enum NormalMapState {
    Absent,
    Pending,
    Ready(PreparedImageResource),
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueuedSpriteItem {
    /// Runtime entity that produced this exact queued item.
    pub entity: Entity,
    pub view_index: usize,
    pub view_order: i32,
    pub target: RenderTarget,
    pub kind: SpriteBatchKind,
    pub unlit: bool,
    pub layer: i32,
    pub world_z: f32,
    pub sort_key: i32,
    pub world_sort_y: f32,
    pub material: SpriteMaterialKey,
    pub image: Option<PreparedTexture2d>,
    pub normal_map: NormalMapState,
    pub material_extension: Option<Arc<PreparedMaterial2d>>,
    pub source_order: u64,
    pub instance: SpriteInstance,
    pub tile_chunk: Option<SpriteTileChunk>,
    pub(crate) pickable: bool,
}

/// The beginning of a visible run in one immutable world-space tile chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct SpriteTileChunk {
    pub view: RenderViewId,
    pub entity: Entity,
    pub change: DirtyTileChunk,
    pub(crate) geometry: Arc<[SpriteInstance]>,
    pub(crate) first_instance: usize,
    pub(crate) world_translation: Vec2,
}

impl SpriteTileChunk {
    pub(super) fn is_followed_by(&self, count: usize, next: &Self) -> bool {
        self.view == next.view
            && self.entity == next.entity
            && self.change == next.change
            && self.world_translation == next.world_translation
            && Arc::ptr_eq(&self.geometry, &next.geometry)
            && self.first_instance.checked_add(count) == Some(next.first_instance)
    }
}

/// One material binding and its auxiliary Image versions frozen during Extract.
///
/// The immutable value is shared across Sprite, Tilemap cells, Views and batches. Queue never
/// resolves its original texture handles against a later Image preparation cache.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMaterial2d {
    pub binding: ShaderMaterial2d,
    /// Additional textures sorted by their declared shader binding.
    pub textures: Vec<(u32, PreparedTexture2d)>,
}

/// An immutable sampled image or a dependency on a producer in the same frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedTexture2d {
    Image(PreparedImageSnapshot),
    Product(AssetProductRef, PreparedImageSnapshot),
    Inline(PreparedImageResource),
    RenderTarget(Handle<RenderImage2d>),
}

impl PreparedTexture2d {
    pub fn asset(&self) -> Option<&PreparedImageSnapshot> {
        match self {
            Self::Image(image) | Self::Product(_, image) => Some(image),
            Self::Inline(_) | Self::RenderTarget(_) => None,
        }
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn extent(&self) -> Option<ImageExtent> {
        self.resource().map(PreparedImageResource::extent)
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn resource(&self) -> Option<&PreparedImageResource> {
        match self {
            Self::Image(image) | Self::Product(_, image) => Some(image.resource()),
            Self::Inline(image) => Some(image),
            Self::RenderTarget(_) => None,
        }
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn matches_ref(&self, source: &TextureRef) -> bool {
        match (self, source) {
            (Self::Image(image), TextureRef::Image(AssetSlot::Handle(handle))) => {
                image.identity().key() == nara_render_core::image::image_resource_key(*handle)
            }
            (Self::Product(product, _), TextureRef::Image(AssetSlot::Product(expected))) => {
                product == expected
            }
            (Self::Inline(image), TextureRef::Image(AssetSlot::Inline(expected))) => {
                image.content_hash() == expected.content_hash()
            }
            (Self::RenderTarget(target), TextureRef::RenderTarget(expected)) => target == expected,
            _ => false,
        }
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn target(&self) -> Option<Handle<RenderImage2d>> {
        match self {
            Self::RenderTarget(target) => Some(*target),
            Self::Image(_) | Self::Product(..) | Self::Inline(_) => None,
        }
    }
}

impl From<PreparedImageSnapshot> for PreparedTexture2d {
    fn from(image: PreparedImageSnapshot) -> Self {
        Self::Image(image)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SpriteMaterialKey {
    pub(crate) glyph: Option<GlyphDraw>,
    pub sampler: SamplerDescriptor,
    pub alpha_mode: AlphaMode,
}

impl SpriteMaterialKey {
    #[must_use]
    pub fn from_material(material: &SpriteMaterial) -> Self {
        Self {
            glyph: None,
            sampler: material.sampler,
            alpha_mode: material.alpha_mode,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct QueuedSpriteItems {
    items: Vec<QueuedSpriteItem>,
    pub(super) surfaces: Arc<HashMap<Entity, super::surface::CapturedSurface2d>>,
    pub(super) tilemap_surfaces: Arc<HashMap<Entity, super::surface::CapturedSurface2d>>,
    #[cfg(feature = "wgpu")]
    pub(super) views: Option<Arc<[nara_render_core::ExtractedView]>>,
    #[cfg(feature = "wgpu")]
    pub(super) snapshot: Option<Arc<SpriteSnapshot>>,
    #[cfg(feature = "wgpu")]
    pub(super) canvas_order: CanvasQueueOrder,
    #[cfg(feature = "wgpu")]
    pub(super) source_orders: Option<Arc<nara_ecs::EntityHashMap<u64>>>,
}

#[cfg(feature = "wgpu")]
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct CanvasQueueOrder {
    pub(super) enabled: bool,
    pub(super) first: std::collections::HashMap<(usize, Entity), crate::sprite::PainterOrder>,
}

impl QueuedSpriteItems {
    pub(super) fn trim(&mut self, usage: &mut super::capacity::Usage) {
        usage.trim_vec(&mut self.items);
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    pub(crate) fn push(&mut self, item: QueuedSpriteItem) {
        self.items.push(item);
    }

    pub(crate) fn sort(&mut self) {
        use super::queue::compare_queued_sprite_items;
        let compare = |a: &QueuedSpriteItem, b: &QueuedSpriteItem| {
            #[cfg(feature = "wgpu")]
            if let Some(orders) = self
                .source_orders
                .as_deref()
                .filter(|orders| !orders.is_empty())
            {
                let order = |entity| super::scene::source_order(Some(orders), entity);
                return super::queue::compare_painter_keys(a, b)
                    .then_with(|| order(a.entity).cmp(&order(b.entity)))
                    .then_with(|| a.source_order.cmp(&b.source_order));
            }
            compare_queued_sprite_items(a, b)
        };
        // Each extracted quad gets a distinct source_order, including repeated draws
        // from one owner. Tilemaps reserve a contiguous range for their cells. The
        // view index distinguishes projections of the same source across cameras.
        self.items.sort_unstable_by(compare);
    }

    #[must_use]
    pub fn as_slice(&self) -> &[QueuedSpriteItem] {
        &self.items
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// A slice of the frame's shared projection stream. Retained packets own their snapshot.
#[derive(Clone)]
pub struct SpriteInstances {
    pub(super) data: Arc<Vec<SpriteInstance>>,
    pub(super) range: std::ops::Range<usize>,
}

impl SpriteInstances {
    pub fn as_slice(&self) -> &[SpriteInstance] {
        &self.data[self.range.clone()]
    }
    #[cfg(feature = "wgpu")]
    pub(crate) fn slice(&self, range: std::ops::Range<usize>) -> Self {
        assert!(range.start <= range.end && range.end <= self.len());
        Self {
            data: self.data.clone(),
            range: self.range.start + range.start..self.range.start + range.end,
        }
    }
}
impl std::fmt::Debug for SpriteInstances {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}
impl PartialEq for SpriteInstances {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}
impl PartialEq<Vec<SpriteInstance>> for SpriteInstances {
    fn eq(&self, other: &Vec<SpriteInstance>) -> bool {
        self.as_slice() == other.as_slice()
    }
}
impl From<Vec<SpriteInstance>> for SpriteInstances {
    fn from(data: Vec<SpriteInstance>) -> Self {
        Self {
            range: 0..data.len(),
            data: Arc::new(data),
        }
    }
}
impl FromIterator<SpriteInstance> for SpriteInstances {
    fn from_iter<T: IntoIterator<Item = SpriteInstance>>(iter: T) -> Self {
        Vec::from_iter(iter).into()
    }
}
impl std::ops::Deref for SpriteInstances {
    type Target = [SpriteInstance];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}
impl std::ops::DerefMut for SpriteInstances {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if Arc::get_mut(&mut self.data).is_none() {
            *self = self.as_slice().to_vec().into();
        }
        &mut Arc::get_mut(&mut self.data).unwrap()[self.range.clone()]
    }
}
impl<'a> IntoIterator for &'a SpriteInstances {
    type Item = &'a SpriteInstance;
    type IntoIter = std::slice::Iter<'a, SpriteInstance>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpriteBatch {
    pub view_index: usize,
    pub view_order: i32,
    pub target: RenderTarget,
    pub kind: SpriteBatchKind,
    pub unlit: bool,
    pub layer: i32,
    pub sort_key: i32,
    pub material: SpriteMaterialKey,
    pub image: Option<PreparedTexture2d>,
    pub normal_map: NormalMapState,
    pub material_extension: Option<Arc<PreparedMaterial2d>>,
    /// Visible clip-space quads. Resident tiles reference their world-space geometry separately.
    pub instances: SpriteInstances,
    pub tile_chunk: Option<SpriteTileChunk>,
}

#[cfg(feature = "wgpu")]
impl SpriteBatch {
    pub(crate) fn painter_order(&self) -> crate::sprite::PainterOrder {
        crate::sprite::PainterOrder {
            layer: self.layer,
            sort_key: self.sort_key,
            ..Default::default()
        }
    }

    pub(crate) fn frame_images(
        &self,
        original: bool,
    ) -> impl Iterator<Item = Handle<RenderImage2d>> + '_ {
        self.image
            .iter()
            .filter(move |_| original)
            .filter_map(PreparedTexture2d::target)
            .chain(
                self.material_extension
                    .iter()
                    .flat_map(|material| material.textures.iter())
                    .filter_map(|(_, texture)| texture.target()),
            )
    }
}

#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct SpriteBatches {
    pub(super) batches: Arc<Vec<SpriteBatch>>,
    pub(crate) surfaces: Arc<HashMap<Entity, super::surface::CapturedSurface2d>>,
    pub(crate) tilemap_surfaces: Arc<HashMap<Entity, super::surface::CapturedSurface2d>>,
    #[cfg(feature = "wgpu")]
    pub(super) views: Option<Arc<[nara_render_core::ExtractedView]>>,
    #[cfg(feature = "wgpu")]
    pub(crate) picks: Arc<[crate::sprite_render::presentation::PickQuad2d]>,
    #[cfg(feature = "wgpu")]
    pub(crate) owners: Option<Arc<[Entity]>>,
    #[cfg(feature = "wgpu")]
    /// Empty when each batch's layer and group describe every instance's painter key.
    pub(crate) painter_orders: Arc<[crate::sprite::PainterOrder]>,
    #[cfg(feature = "wgpu")]
    pub(super) snapshot: Option<Arc<SpriteSnapshot>>,
    #[cfg(feature = "wgpu")]
    pub(crate) canvas_orders: Arc<[(usize, Entity, crate::sprite::PainterOrder)]>,
}

impl SpriteBatches {
    #[cfg(feature = "wgpu")]
    pub(crate) fn glyphs(&self) -> Option<&super::extract::GlyphFrame> {
        self.snapshot.as_ref().map(|s| &s.glyphs)
    }
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "wgpu")]
    #[must_use]
    pub(crate) fn has_any_surfaces(&self) -> bool {
        !self.surfaces.is_empty() || !self.tilemap_surfaces.is_empty()
    }

    #[cfg(feature = "wgpu")]
    #[must_use]
    pub(crate) fn surface_for(
        &self,
        owner: Entity,
        kind: SpriteBatchKind,
    ) -> Option<&super::surface::CapturedSurface2d> {
        if kind == SpriteBatchKind::Tilemap
            && let Some(surface) = self.tilemap_surfaces.get(&owner)
        {
            return Some(surface);
        }
        self.surfaces.get(&owner)
    }

    #[cfg(all(test, feature = "wgpu"))]
    pub(crate) fn replace(&mut self, batches: Vec<SpriteBatch>) {
        self.batches = batches.into();
        self.surfaces = Arc::default();
        self.tilemap_surfaces = Arc::default();
        #[cfg(feature = "wgpu")]
        {
            self.views = None;
            self.picks = Arc::default();
            self.owners = None;
            self.painter_orders = Arc::default();
            self.snapshot = None;
            self.canvas_orders = Arc::default();
        }
    }

    #[must_use]
    pub fn as_slice(&self) -> &[SpriteBatch] {
        &self.batches
    }

    pub fn for_view(&self, view_index: usize) -> impl Iterator<Item = &SpriteBatch> {
        self.batches
            .iter()
            .filter(move |batch| batch.view_index == view_index)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.batches.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    #[must_use]
    pub fn total_instances(&self) -> usize {
        self.batches.iter().map(|batch| batch.instances.len()).sum()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Resource)]
pub struct SpriteRenderStats {
    pub text_layout: super::Text2dLayoutStats,
    pub tile_animation: crate::tilemap::TileAnimationStats,
    pub extracted_sprites: u32,
    pub extracted_tile_cells: u32,
    pub missing_tilesets: u32,
    pub invalid_tile_regions: u32,
    pub unprepared_textures: u32,
    pub invalid_texture_regions: u32,
    pub queued_items: u32,
    pub batches: u32,
}
