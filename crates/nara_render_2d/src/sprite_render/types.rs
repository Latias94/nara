use std::{collections::BTreeMap, sync::Arc};

use crate::material::{AlphaMode2d, Material2dBinding, SamplerDescriptor};
use crate::sprite::TextureRegion;
use crate::tilemap::{DirtyTileChunk, TileChunkCoord, TileCoord, TileIndex};
use crate::trail::TrailVertex;
use nara_asset::Handle;
use nara_core::{Color, Vec2};
use nara_ecs::{Entity, Resource};
use nara_render_core::image::{ImageAsset, PreparedImageSnapshot};
use nara_render_core::{RenderTarget, RenderViewId};
use nara_render_data::RenderLayers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractedSpriteKind {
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
            ExtractedSpriteKind::Sprite => Self::Sprite,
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
    pub material: ExtractedSpriteMaterial,
    pub material_extension: Option<Arc<PreparedMaterial2d>>,
    pub texture_region: TextureUvRect,
    pub world_center: Vec2,
    pub world_x_axis: Vec2,
    pub world_y_axis: Vec2,
    pub color: Color,
    pub layer: i32,
    /// Scene depth added to the authored layer for painter ordering.
    pub world_z: f32,
    pub sort_key: i32,
    pub world_sort_y: f32,
    pub(crate) tracks_world_sort_y: bool,
    pub(crate) center_from_entity: Option<Vec2>,
    pub(crate) sort_y_from_entity: Option<f32>,
    pub(crate) pickable: bool,
    pub(crate) trail_end: Option<TrailVertex>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedSpriteMaterial {
    pub image: Option<Handle<ImageAsset>>,
    pub sampler: SamplerDescriptor,
    pub alpha_mode: AlphaMode2d,
    pub tint: Color,
}

impl ExtractedSpriteMaterial {
    #[must_use]
    pub fn from_color(tint: Color) -> Self {
        Self {
            image: None,
            sampler: SamplerDescriptor::default(),
            alpha_mode: AlphaMode2d::Blend,
            tint,
        }
    }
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

type CapturedTileChunks =
    BTreeMap<(Entity, TileChunkCoord), (DirtyTileChunk, Arc<[SpriteInstance]>)>;

#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct ExtractedSprites {
    sprites: Vec<ExtractedSprite>,
    tile_chunks: CapturedTileChunks,
    tile_offsets: Vec<usize>,
}

impl ExtractedSprites {
    pub(crate) fn push(&mut self, sprite: ExtractedSprite) {
        self.sprites.push(sprite);
    }

    pub(crate) fn clear(&mut self) {
        self.sprites.clear();
        self.tile_chunks.clear();
        self.tile_offsets.clear();
    }

    pub(super) fn capture_tile_chunks(
        &mut self,
        entity: Entity,
        start: usize,
        revisions: impl Iterator<Item = DirtyTileChunk>,
        previous: &Self,
    ) {
        if start == self.sprites.len() {
            return;
        }
        self.tile_offsets.resize(self.sprites.len(), 0);
        let mut cells = BTreeMap::<TileChunkCoord, Vec<usize>>::new();
        for (offset, sprite) in self.sprites[start..].iter().enumerate() {
            if let ExtractedSpriteKind::TilemapCell { coord, .. } = sprite.kind {
                cells.entry(coord.chunk()).or_default().push(start + offset);
            }
        }
        for change in revisions {
            let Some(mut indices) = cells.remove(&change.coord) else {
                continue;
            };
            // A visible run can use a single instance range whenever its cells stay adjacent
            // in painter order. Each cell in this chunk has the same layer, Z and sort key.
            indices.sort_unstable_by(|&left, &right| {
                crate::sprite::compare_world_sort_y(
                    self.sprites[left].world_sort_y,
                    self.sprites[right].world_sort_y,
                )
                .then_with(|| left.cmp(&right))
            });
            for (offset, &index) in indices.iter().enumerate() {
                self.tile_offsets[index] = offset;
            }
            let instances = indices
                .iter()
                .map(|&index| SpriteInstance::from_world(&self.sprites[index]));
            let key = (entity, change.coord);
            // Local revisions can repeat on replacement and do not track transforms or atlas
            // changes. Reuse the immutable geometry identity while the world vertices agree.
            let geometry = previous
                .tile_chunks
                .get(&key)
                .filter(|(_, geometry)| {
                    geometry.len() == indices.len()
                        && geometry
                            .iter()
                            .zip(instances.clone())
                            .all(|(old, new)| old.vertex_bits() == new.vertex_bits())
                })
                .map_or_else(|| instances.collect(), |(_, geometry)| Arc::clone(geometry));
            self.tile_chunks.insert(key, (change, geometry));
        }
    }

    pub(super) fn tile_chunk(
        &self,
        index: usize,
        sprite: &ExtractedSprite,
    ) -> Option<(&DirtyTileChunk, &Arc<[SpriteInstance]>, usize)> {
        let ExtractedSpriteKind::TilemapCell { coord, .. } = sprite.kind else {
            return None;
        };
        let (change, geometry) = self.tile_chunks.get(&(sprite.entity, coord.chunk()))?;
        Some((change, geometry, self.tile_offsets[index]))
    }

    #[must_use]
    pub fn as_slice(&self) -> &[ExtractedSprite] {
        &self.sprites
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.sprites.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sprites.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpriteInstance {
    pub center: Vec2,
    pub x_axis: Vec2,
    pub y_axis: Vec2,
    pub color: Color,
    pub uv: TextureUvRect,
    pub(crate) trail_end: Option<TrailVertex>,
}

impl SpriteInstance {
    fn from_world(sprite: &ExtractedSprite) -> Self {
        Self {
            center: sprite.world_center,
            x_axis: sprite.world_x_axis,
            y_axis: sprite.world_y_axis,
            color: sprite.color,
            uv: sprite.texture_region,
            trail_end: sprite.trail_end,
        }
    }

    fn vertex_bits(self) -> [u32; 14] {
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
            trail_end: None,
        }
    }

    #[must_use]
    pub fn half_size(self) -> Vec2 {
        Vec2::new(self.x_axis.length(), self.y_axis.length())
    }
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
    pub image: Option<PreparedImageSnapshot>,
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

/// One material binding and its exact Image versions frozen during Extract.
///
/// The immutable value is shared across Sprite, Tilemap cells, Views and batches. Queue never
/// resolves its original texture handles against a later Image preparation cache.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMaterial2d {
    pub binding: Material2dBinding,
    /// Additional textures sorted by their declared shader binding.
    pub textures: Vec<(u32, PreparedImageSnapshot)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SpriteMaterialKey {
    pub sampler: SamplerDescriptor,
    pub alpha_mode: AlphaMode2d,
}

impl SpriteMaterialKey {
    #[must_use]
    pub fn from_material(material: ExtractedSpriteMaterial) -> Self {
        Self {
            sampler: material.sampler,
            alpha_mode: material.alpha_mode,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct QueuedSpriteItems {
    items: Vec<QueuedSpriteItem>,
    #[cfg(feature = "wgpu")]
    pub(super) views: Option<Arc<[nara_render_core::ExtractedView]>>,
}

impl QueuedSpriteItems {
    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    pub(crate) fn push(&mut self, item: QueuedSpriteItem) {
        self.items.push(item);
    }

    pub(crate) fn sort(&mut self) {
        self.items
            .sort_by(crate::sprite_render::queue::compare_queued_sprite_items);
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
    pub image: Option<PreparedImageSnapshot>,
    pub material_extension: Option<Arc<PreparedMaterial2d>>,
    /// Visible clip-space quads. Resident tiles reference their world-space geometry separately.
    pub instances: Vec<SpriteInstance>,
    pub tile_chunk: Option<SpriteTileChunk>,
}

#[derive(Debug, Default, Clone, PartialEq, Resource)]
pub struct SpriteBatches {
    batches: Arc<[SpriteBatch]>,
    #[cfg(feature = "wgpu")]
    pub(super) views: Option<Arc<[nara_render_core::ExtractedView]>>,
    #[cfg(feature = "wgpu")]
    pub(crate) picks: Arc<[crate::sprite_render::presentation::PickQuad2d]>,
}

impl SpriteBatches {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn replace(&mut self, batches: Vec<SpriteBatch>) {
        self.batches = batches.into();
        #[cfg(feature = "wgpu")]
        {
            self.views = None;
            self.picks = Arc::default();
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
    pub extracted_sprites: u32,
    pub extracted_tile_cells: u32,
    pub missing_materials: u32,
    pub missing_tilesets: u32,
    pub invalid_tile_regions: u32,
    pub unprepared_textures: u32,
    pub invalid_texture_regions: u32,
    pub queued_items: u32,
    pub batches: u32,
}
