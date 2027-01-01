//! Code-first tilemaps and atlas layouts.

#[cfg(feature = "tilemap-source-hydration")]
mod hydration;
mod terrain;

use std::{collections::BTreeMap, sync::Arc};

use crate::material::{AlphaMode, SamplerDescriptor};
use nara_asset::Handle;
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_render_core::image::ImageAsset;
use nara_scene::spatial::{GlobalTransform, Transform};

pub use crate::material::SpriteMaterial as TileSetMaterial;
#[cfg(feature = "tilemap-source-hydration")]
pub use hydration::{TilemapSourceHydrationPlugin, TilemapSourceHydrationSet};
use nara_asset::tilemap::{LogicalTile, TilemapTerrainConfig};
use terrain::VisualPlane;

pub use nara_asset::tilemap::{
    HexAxial, MAX_TILESET_SOURCE_BYTES, MAX_TILESET_TILES, TerrainGroupMask, TileAtlasLayout,
    TileAtlasRegion, TileAutoLayerDef, TileAutotileRule, TileChunkCoord, TileChunkSizeError,
    TileCoord, TileDefinition, TileGridProjection2d, TileGridTopology, TileIndex,
    TileNeighborMatch, TileRect, TileRotation, TileRuleCandidate, TileRuleNeighbors,
    TileRuleSymmetry, TileSetAsset, TileSetAssetError, TileSetLoader, TileSetLoaderError,
    TileSetMaps, TileStaggerAxis, TileStaggerIndex, TileTerrain, TileTerrainId, TileTransform,
    TilemapConsumer, TilemapDirtyRegion, TilemapMutationLog, TilemapSnapshot, TilemapSyncRevisions,
};

pub use nara_render_data::{
    TileAnimation, TileAnimationError, TileAnimationFrame, TileAnimationTable,
};

/// Shared virtual-time playback for all tilemaps. Sub-millisecond fractions survive pauses.
#[derive(Debug, Clone, nara_ecs::Resource)]
pub struct TileAnimationClock {
    pub elapsed_ms: u64,
    pub paused: bool,
    pub speed: f32,
    remainder_ns: f64,
}
impl Default for TileAnimationClock {
    fn default() -> Self {
        Self {
            elapsed_ms: 0,
            paused: false,
            speed: 1.0,
            remainder_ns: 0.0,
        }
    }
}
impl TileAnimationClock {
    pub fn advance(&mut self, delta: std::time::Duration) {
        if self.paused || !self.speed.is_finite() || self.speed <= 0.0 {
            return;
        }
        // Accumulate in nanoseconds so integer sub-millisecond ticks land on exact boundaries.
        let ns = self.remainder_ns + delta.as_nanos() as f64 * f64::from(self.speed);
        self.elapsed_ms = self.elapsed_ms.saturating_add((ns / 1_000_000.0) as u64);
        self.remainder_ns = ns % 1_000_000.0;
    }
}

pub const DEFAULT_TILE_SIZE: Vec2 = Vec2::new(16.0, 16.0);
pub const DEFAULT_CHUNK_SIZE: i32 = nara_asset::tilemap::SYNC_CHUNK_SIDE;

#[cfg(test)]
mod tests {
    use super::{TileChunkCoord, TileChunkSizeError, TileCoord};

    #[test]
    fn clock_preserves_submillisecond_ticks_and_ignores_invalid_speeds() {
        let mut clock = super::TileAnimationClock::default();
        for _ in 0..10 {
            clock.advance(std::time::Duration::from_micros(100));
        }
        for speed in [-1.0, 0.0, f32::NAN, f32::INFINITY] {
            clock.speed = speed;
            clock.advance(std::time::Duration::from_secs(1));
        }
        assert_eq!(clock.elapsed_ms, 1);
    }

    #[test]
    fn chunk_size_conversion_rejects_zero_and_negative_sizes() {
        let coord = TileCoord::new(-33, 33);
        for size in [0, -1, i32::MIN] {
            assert_eq!(
                coord.chunk_with_size(size),
                Err(TileChunkSizeError::NonPositive(size))
            );
            assert_eq!(
                TileChunkCoord::from_tile_coord(coord, size),
                Err(TileChunkSizeError::NonPositive(size))
            );
        }
    }

    #[test]
    fn chunk_size_conversion_preserves_euclidean_coordinates() {
        assert_eq!(
            TileCoord::new(-33, 33).chunk_with_size(32),
            Ok(TileChunkCoord::new(-2, 1))
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileCell {
    pub tile: TileIndex,
    pub color: Color,
    /// Mirrors the tile's texture horizontally before rotation.
    #[cfg_attr(feature = "serde", serde(default))]
    pub flip_x: bool,
    /// Mirrors the tile's texture vertically before rotation.
    #[cfg_attr(feature = "serde", serde(default))]
    pub flip_y: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    pub rotation: TileRotation,
}

impl TileCell {
    /// Decode the optional orientation plane without changing the cell footprint.
    #[must_use]
    pub fn from_authored(tile: TileIndex, (x, y, turns): (bool, bool, u8)) -> Self {
        let transform = TileTransform::from_turns(x, y, turns);
        Self::new(tile)
            .with_flip(x, y)
            .with_rotation(transform.rotation)
    }

    #[must_use]
    pub const fn new(tile: TileIndex) -> Self {
        Self {
            tile,
            color: Color::WHITE,
            flip_x: false,
            flip_y: false,
            rotation: TileRotation::None,
        }
    }

    #[must_use]
    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    #[must_use]
    pub const fn with_flip(mut self, flip_x: bool, flip_y: bool) -> Self {
        self.flip_x = flip_x;
        self.flip_y = flip_y;
        self
    }

    #[must_use]
    pub const fn with_rotation(mut self, rotation: TileRotation) -> Self {
        self.rotation = rotation;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Component)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TileLayer {
    pub index: i32,
}

impl TileLayer {
    #[must_use]
    pub const fn new(index: i32) -> Self {
        Self { index }
    }
}

impl Default for TileLayer {
    fn default() -> Self {
        Self::new(0)
    }
}

/// Optional runtime image handles bound to a [`TileSet`]'s companion surface map slots.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileSetMapHandles {
    pub normal_map: Option<Handle<ImageAsset>>,
    pub specular_roughness_map: Option<Handle<ImageAsset>>,
    pub mask_map: Option<Handle<ImageAsset>>,
}

impl TileSetMapHandles {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.normal_map.is_none()
            && self.specular_roughness_map.is_none()
            && self.mask_map.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TileSet {
    tile_size: Vec2,
    material: TileSetMaterial,
    atlas: Option<TileAtlasLayout>,
    pub(crate) animations: Arc<TileAnimationTable>,
    normal_map: Option<Handle<ImageAsset>>,
    specular_roughness_map: Option<Handle<ImageAsset>>,
    mask_map: Option<Handle<ImageAsset>>,
    maps: TileSetMaps,
}

/// Per-view queue totals. CPU evaluation precedes fine culling. Only submitted
/// animated quads contribute to the dynamic GPU upload budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TileAnimationStats {
    pub static_tiles: usize,
    pub animated_tiles: usize,
    pub frame_eval_count: usize,
    pub dynamic_upload_bytes: usize,
}

impl TileAnimationStats {
    pub const INSTANCE_BYTES: usize = std::mem::size_of::<[f32; 14]>();
}

impl TileSet {
    pub fn from_asset(
        image: impl Into<nara_asset::TextureRef>,
        asset: &TileSetAsset,
    ) -> Result<Self, TileSetAssetError> {
        Self::from_asset_with_maps(image, asset, TileSetMapHandles::default())
    }

    pub fn from_asset_with_maps(
        image: impl Into<nara_asset::TextureRef>,
        asset: &TileSetAsset,
        map_handles: TileSetMapHandles,
    ) -> Result<Self, TileSetAssetError> {
        let mut set = Self::from_image(image, asset.layout.clone())
            .with_sampler(asset.sampler)
            .with_surface_maps(map_handles)
            .with_map_metadata(asset.maps);
        set.animations = Arc::new(nara_render_data::tile_animation_table(asset)?);
        Ok(set)
    }

    #[must_use]
    pub fn new(tile_size: Vec2) -> Self {
        Self {
            tile_size,
            material: TileSetMaterial::default(),
            atlas: None,
            animations: Arc::default(),
            normal_map: None,
            specular_roughness_map: None,
            mask_map: None,
            maps: TileSetMaps::default(),
        }
    }

    #[must_use]
    pub fn from_image(image: impl Into<nara_asset::TextureRef>, atlas: TileAtlasLayout) -> Self {
        Self {
            tile_size: atlas.tile_size,
            material: TileSetMaterial::from_image(image),
            atlas: Some(atlas),
            animations: Arc::default(),
            normal_map: None,
            specular_roughness_map: None,
            mask_map: None,
            maps: TileSetMaps::default(),
        }
    }

    #[must_use]
    pub fn with_image(
        mut self,
        image: impl Into<nara_asset::TextureRef>,
        atlas: TileAtlasLayout,
    ) -> Self {
        self.tile_size = atlas.tile_size;
        self.material.texture = Some(image.into());
        self.atlas = Some(atlas);
        self
    }

    #[must_use]
    pub fn with_sampler(mut self, sampler: SamplerDescriptor) -> Self {
        self.material.sampler = sampler;
        self
    }

    #[must_use]
    pub fn with_alpha_mode(mut self, alpha_mode: AlphaMode) -> Self {
        self.material.alpha_mode = alpha_mode;
        self
    }

    #[must_use]
    pub fn with_tint(mut self, tint: Color) -> Self {
        self.material.tint = tint;
        self
    }

    #[must_use]
    pub const fn with_normal_map(mut self, image: Handle<ImageAsset>) -> Self {
        self.normal_map = Some(image);
        self
    }

    #[must_use]
    pub const fn with_specular_roughness_map(mut self, image: Handle<ImageAsset>) -> Self {
        self.specular_roughness_map = Some(image);
        self
    }

    #[must_use]
    pub const fn with_mask_map(mut self, image: Handle<ImageAsset>) -> Self {
        self.mask_map = Some(image);
        self
    }

    #[must_use]
    pub const fn with_surface_maps(mut self, handles: TileSetMapHandles) -> Self {
        self.normal_map = handles.normal_map;
        self.specular_roughness_map = handles.specular_roughness_map;
        self.mask_map = handles.mask_map;
        self
    }

    #[must_use]
    pub const fn with_map_metadata(mut self, maps: TileSetMaps) -> Self {
        self.maps = maps;
        self
    }

    #[must_use]
    pub const fn normal_map(&self) -> Option<Handle<ImageAsset>> {
        self.normal_map
    }

    #[must_use]
    pub const fn specular_roughness_map(&self) -> Option<Handle<ImageAsset>> {
        self.specular_roughness_map
    }

    #[must_use]
    pub const fn mask_map(&self) -> Option<Handle<ImageAsset>> {
        self.mask_map
    }

    #[must_use]
    pub const fn surface_maps(&self) -> TileSetMapHandles {
        TileSetMapHandles {
            normal_map: self.normal_map,
            specular_roughness_map: self.specular_roughness_map,
            mask_map: self.mask_map,
        }
    }

    #[must_use]
    pub const fn maps(&self) -> TileSetMaps {
        self.maps
    }

    #[must_use]
    pub const fn has_surface_maps(&self) -> bool {
        self.normal_map.is_some()
            || self.specular_roughness_map.is_some()
            || self.mask_map.is_some()
    }

    #[must_use]
    pub fn normalized_region(&self, tile: TileIndex) -> Option<TileAtlasRegion> {
        self.material.texture.as_ref()?;
        self.atlas.as_ref()?.normalized_region(tile)
    }

    #[must_use]
    pub const fn tile_size(&self) -> Vec2 {
        self.tile_size
    }

    #[must_use]
    pub const fn material(&self) -> &TileSetMaterial {
        &self.material
    }

    #[must_use]
    pub fn resolve_animated_tile(&self, tile_id: u32, elapsed_ms: u64) -> u32 {
        self.animations
            .get(&tile_id)
            .map_or(tile_id, |clip| clip.resolve_tile_id(elapsed_ms))
    }

    /// Frame IDs refer directly to atlas cells. Animations never recurse.
    pub fn with_tile_animation(
        mut self,
        base_tile_id: u32,
        frames: impl Into<Vec<TileAnimationFrame>>,
    ) -> Result<Self, TileAnimationError> {
        let clip = TileAnimation::new(frames)?;
        if let Some(atlas) = &self.atlas {
            for id in std::iter::once(base_tile_id).chain(clip.frames().iter().map(|f| f.tile_id)) {
                if atlas.normalized_region(TileIndex(id)).is_none() {
                    return Err(TileAnimationError::OutsideAtlas(id));
                }
            }
        }
        Arc::make_mut(&mut self.animations).insert(base_tile_id, clip);
        Ok(self)
    }

    #[must_use]
    pub fn atlas(&self) -> Option<TileAtlasLayout> {
        self.atlas.clone()
    }
}

impl Default for TileSet {
    fn default() -> Self {
        Self::new(DEFAULT_TILE_SIZE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DirtyTileChunk {
    pub coord: TileChunkCoord,
    pub revision: u64,
}

#[derive(Debug, Default, Clone)]
struct TileChunkState {
    revision: u64,
    cell_count: usize,
    dirty: bool,
}

#[derive(Debug, Component)]
#[require(Transform)]
pub struct Tilemap {
    pub tileset: Option<Handle<TileSet>>,
    #[cfg(feature = "tilemap-source-hydration")]
    authored_tileset: Option<TileSet>,
    pub tile_size: Vec2,
    pub projection: TileGridProjection2d,
    /// Optional centered quad size in local units for art that overhangs a cell.
    pub sprite_size: Option<Vec2>,
    pub layer: TileLayer,
    /// Explicit sort group within a layer. Y sorting never crosses this key.
    pub sort_key: i32,
    /// Local offset from each cell center used for descending world-Y order.
    /// Without an anchor, orthogonal cells keep authored order at Y = 0.
    /// Projected cells use their local Y for painter ordering.
    pub y_sort_anchor: Option<Vec2>,
    cells: BTreeMap<TileCoord, TileCell>,
    planes: Vec<VisualPlane>,
    chunks: BTreeMap<TileChunkCoord, TileChunkState>,
    next_dirty_revision: u64,
    visual_epoch: u64,
    mutations: TilemapMutationLog,
    #[cfg(any(feature = "sprite-render", feature = "tilemap-source-hydration"))]
    instance: Arc<()>,
}

impl Clone for Tilemap {
    fn clone(&self) -> Self {
        Self {
            tileset: self.tileset,
            #[cfg(feature = "tilemap-source-hydration")]
            authored_tileset: self.authored_tileset.clone(),
            tile_size: self.tile_size,
            projection: self.projection,
            sprite_size: self.sprite_size,
            layer: self.layer,
            sort_key: self.sort_key,
            y_sort_anchor: self.y_sort_anchor,
            cells: self.cells.clone(),
            planes: self.planes.clone(),
            chunks: self.chunks.clone(),
            next_dirty_revision: self.next_dirty_revision,
            visual_epoch: self.visual_epoch,
            mutations: self.mutations.fork(),
            #[cfg(any(feature = "sprite-render", feature = "tilemap-source-hydration"))]
            instance: Arc::new(()),
        }
    }
}

impl PartialEq for Tilemap {
    fn eq(&self, other: &Self) -> bool {
        self.tileset == other.tileset
            && self.authored_tileset() == other.authored_tileset()
            && self.tile_size == other.tile_size
            && self.projection == other.projection
            && self.sprite_size == other.sprite_size
            && self.layer == other.layer
            && self.sort_key == other.sort_key
            && self.y_sort_anchor == other.y_sort_anchor
            && self.cells == other.cells
            && self.planes == other.planes
            && self.same_inputs(other)
            && self.next_dirty_revision == other.next_dirty_revision
            && self.dirty_chunks().eq(other.dirty_chunks())
    }
}

impl Tilemap {
    /// Finishes the builder with a render-layer component for spawning the entity.
    #[must_use]
    pub fn into_layered_bundle(self, layers: crate::RenderLayers) -> (Self, crate::RenderLayers) {
        (self, layers)
    }
    /// Adds or replaces a cell using the usual chunk invalidation path.
    #[must_use]
    pub fn with_cell(mut self, coord: TileCoord, cell: TileCell) -> Self {
        self.set_cell(coord, cell);
        self
    }

    #[must_use]
    pub fn new(tile_size: Vec2) -> Self {
        Self {
            tileset: None,
            #[cfg(feature = "tilemap-source-hydration")]
            authored_tileset: None,
            tile_size,
            projection: TileGridProjection2d::Orthogonal,
            sprite_size: None,
            layer: TileLayer::default(),
            sort_key: 0,
            y_sort_anchor: None,
            cells: BTreeMap::new(),
            planes: Vec::new(),
            chunks: BTreeMap::new(),
            next_dirty_revision: 1,
            visual_epoch: 0,
            mutations: TilemapMutationLog::new(tile_size)
                .with_restore_handler(Self::restore_visuals),
            #[cfg(any(feature = "sprite-render", feature = "tilemap-source-hydration"))]
            instance: Arc::new(()),
        }
    }

    /// Identifies one runtime instance across in-place edits. A cloned map has its own identity.
    #[cfg(any(feature = "sprite-render", feature = "tilemap-source-hydration"))]
    pub(crate) fn instance(&self) -> &Arc<()> {
        &self.instance
    }

    #[cfg(feature = "sprite-render")]
    pub(crate) const fn cell_revision(&self) -> u64 {
        self.next_dirty_revision
    }

    #[must_use]
    pub fn with_tileset(mut self, tileset: Handle<TileSet>) -> Self {
        self.tileset = Some(tileset);
        self
    }

    /// Resolve an unmanaged tileset or the tileset embedded by scene hydration.
    /// Runtime extraction uses the publication-aware lookup below.
    pub fn resolved_tileset<'a>(
        &'a self,
        assets: Option<&'a nara_asset::Assets<TileSet>>,
    ) -> Option<&'a TileSet> {
        self.published_tileset(assets, None)
    }

    pub(crate) fn published_tileset<'a>(
        &'a self,
        assets: Option<&'a nara_asset::Assets<TileSet>>,
        states: Option<&nara_asset::AssetStates>,
    ) -> Option<&'a TileSet> {
        match self.tileset {
            Some(handle) => crate::published_asset(assets?, states, handle),
            None => self.authored_tileset(),
        }
    }

    pub(crate) fn authored_tileset(&self) -> Option<&TileSet> {
        #[cfg(feature = "tilemap-source-hydration")]
        return self.authored_tileset.as_ref();
        #[cfg(not(feature = "tilemap-source-hydration"))]
        None
    }

    #[cfg(feature = "tilemap-source-hydration")]
    pub(super) fn set_authored_tileset(&mut self, tileset: TileSet) {
        self.tileset = None;
        self.authored_tileset = Some(tileset);
    }

    #[must_use]
    pub fn with_layer(mut self, layer: i32) -> Self {
        self.layer = TileLayer::new(layer);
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

    #[must_use]
    pub fn with_projection(mut self, projection: TileGridProjection2d) -> Self {
        self.set_projection(projection);
        self
    }

    pub fn set_projection(&mut self, projection: TileGridProjection2d) {
        if self.needs_visual_sync() {
            self.sync_visual_layers();
        }
        if self.projection != projection {
            self.projection = projection;
            for chunk in self
                .chunks
                .values_mut()
                .filter(|chunk| chunk.cell_count != 0)
            {
                chunk.revision = self.next_dirty_revision;
                self.next_dirty_revision = self.next_dirty_revision.saturating_add(1);
                chunk.dirty = true;
            }
        }
    }

    #[must_use]
    pub fn world_to_tile(&self, world_pos: Vec2, global: &GlobalTransform) -> Option<TileCoord> {
        self.world_to_cell(world_pos, global)
    }

    /// Finds the projected cell containing a world point, including empty cells.
    #[must_use]
    pub fn world_to_cell(&self, world_pos: Vec2, global: &GlobalTransform) -> Option<TileCoord> {
        if !self.valid_tile_size() || !world_pos.is_finite() {
            return None;
        }
        let affine = crate::projected_affine(global)?.as_daffine2();
        let x = affine.matrix2.x_axis;
        let y = affine.matrix2.y_axis;
        let relative = world_pos.as_dvec2() - affine.translation;
        let mut local = relative;
        let det = x.perp_dot(y);
        local.x = relative.perp_dot(y) / det;
        local.y = x.perp_dot(relative) / det;
        self.projection
            .world_to_cell_local_f64(local.to_array(), self.tile_size)
    }

    #[must_use]
    pub fn tile_to_world(&self, coord: TileCoord, global: &GlobalTransform) -> Option<Vec2> {
        self.cell_to_world(coord, global)
    }

    /// Returns the center of a grid cell in world space, including unoccupied cells.
    #[must_use]
    pub fn cell_to_world(&self, coord: TileCoord, global: &GlobalTransform) -> Option<Vec2> {
        let world =
            crate::projected_affine(global)?.transform_point2(self.cell_center_local(coord));
        (self.valid_tile_size() && world.is_finite()).then_some(world)
    }

    #[must_use]
    pub fn cell_center_local(&self, coord: TileCoord) -> Vec2 {
        self.projection.cell_center_local(coord, self.tile_size)
    }

    fn valid_tile_size(&self) -> bool {
        self.tile_size.is_finite() && self.tile_size.cmpgt(Vec2::ZERO).all()
    }

    /// Attach this shared component alongside a code-first map for fixed-step collision.
    /// Hydrated maps install it automatically. Grid navigation consumes the same handle.
    pub fn mutation_log(&self) -> &TilemapMutationLog {
        &self.mutations
    }

    /// Spawn this bundle for code-first fixed-step collision with scene-runtime enabled.
    pub fn into_synced_bundle(
        mut self,
        definitions: &[TileDefinition],
    ) -> (Self, TilemapMutationLog) {
        self.set_tile_definitions(definitions);
        let log = self.mutations.clone();
        (self, log)
    }

    pub fn sync_revisions(&self) -> TilemapSyncRevisions {
        self.mutations.revisions()
    }

    pub fn edit_revision(&self) -> u64 {
        self.sync_revisions().edit_revision
    }

    /// Bind collision metadata for code-first maps, or refresh after a tileset reload.
    pub fn set_tile_definitions(&mut self, definitions: &[TileDefinition]) {
        let log = self.mutations.clone();
        let mut state = log.snapshot();
        self.reconcile_visuals(&mut state);
        state.set_tile_size(self.tile_size);
        if &*state.definitions == definitions {
            return;
        }
        state.definitions = definitions.into();
        for (&coord, &cell) in &self.cells {
            Self::write_manual(&mut state, coord, Some(cell));
        }
    }

    pub fn edit_cells(&mut self, edits: impl IntoIterator<Item = (TileCoord, Option<TileCell>)>) {
        for (coord, cell) in edits {
            match cell {
                Some(value) => self.set_cell(coord, value),
                None => self.remove_cell(coord),
            };
        }
    }

    /// Writes a manual tile, replacing terrain ownership and refreshing its neighbors.
    pub fn set_cell(&mut self, coord: TileCoord, cell: TileCell) -> Option<TileCell> {
        self.edit_manual(coord, Some(cell))
    }

    /// Erases a logical tile and refreshes all visual anchors reading it.
    pub fn remove_cell(&mut self, coord: TileCoord) -> Option<TileCell> {
        self.edit_manual(coord, None)
    }

    fn edit_manual(&mut self, coord: TileCoord, cell: Option<TileCell>) -> Option<TileCell> {
        let log = self.mutations.clone();
        let mut state = log.snapshot();
        self.reconcile_visuals(&mut state);
        let previous = self.get_cell(coord).copied();
        let painted = state.terrain_at(coord.point()).is_some();
        Self::write_manual(&mut state, coord, cell);
        self.update_visual(&mut state, None, coord, cell);
        if painted {
            self.refresh_terrain_neighbors(&mut state, coord);
        }
        previous
    }

    fn write_manual(state: &mut TilemapSnapshot, coord: TileCoord, cell: Option<TileCell>) {
        let collision = cell
            .and_then(|cell| state.definitions.get(cell.tile.raw() as usize))
            .copied()
            .unwrap_or_default();
        let input = cell.map(|cell| LogicalTile::Manual {
            tile: cell.tile,
            color: cell.color,
            transform: TileTransform {
                flip_h: cell.flip_x,
                flip_v: cell.flip_y,
                rotation: cell.rotation,
            },
        });
        state.set_logical_cell(coord.point(), input, collision);
    }

    /// The manual cell or primary auto layer at this anchor. Use [Self::auto_cell]
    /// to query a specific plane when multiple layers overlap.
    #[must_use]
    pub fn get_cell(&self, coord: TileCoord) -> Option<&TileCell> {
        self.cells.get(&coord).or_else(|| self.auto_cell(0, coord))
    }

    /// All drawable tiles, including coincident anchors on different layers.
    pub fn cells(&self) -> impl Iterator<Item = (TileCoord, &TileCell)> + '_ {
        std::iter::once(&self.cells)
            .chain(self.planes.iter().map(|p| &p.cells))
            .flat_map(|cells| cells.iter().map(|(&coord, cell)| (coord, cell)))
    }

    #[cfg(feature = "sprite-render")]
    pub(crate) fn cells_in_chunk(
        &self,
        chunk: TileChunkCoord,
    ) -> impl Iterator<Item = (usize, TileGridTopology, TileCoord, TileCell)> + '_ {
        let origin = chunk
            .x
            .checked_mul(DEFAULT_CHUNK_SIZE)
            .zip(chunk.y.checked_mul(DEFAULT_CHUNK_SIZE));
        let manual = self.planes.partition_point(|p| p.def.z_order_offset < 0);
        let planes = self
            .planes
            .iter()
            .enumerate()
            .map(move |(i, p)| (i + usize::from(i >= manual), p.def.topology, &p.cells));
        std::iter::once((manual, TileGridTopology::Standard, &self.cells))
            .chain(planes)
            .flat_map(move |(rank, topology, cells)| {
                origin.into_iter().flat_map(move |(x, y)| {
                    let last = DEFAULT_CHUNK_SIZE - 1;
                    (x..=x + last)
                        .flat_map(move |x| {
                            cells.range(TileCoord::new(x, y)..=TileCoord::new(x, y + last))
                        })
                        .map(move |(&coord, &cell)| (rank, topology, coord, cell))
                })
            })
    }

    #[must_use]
    pub fn cell_count(&self) -> usize {
        self.cells.len() + self.planes.iter().map(|p| p.cells.len()).sum::<usize>()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cell_count() == 0
    }

    pub fn dirty_chunks(&self) -> impl Iterator<Item = DirtyTileChunk> + '_ {
        self.chunks
            .iter()
            .filter(|(_, chunk)| chunk.dirty)
            .map(|(&coord, chunk)| DirtyTileChunk {
                coord,
                revision: chunk.revision,
            })
    }

    /// Returns the latest revision of every occupied chunk, even after its dirty flag is cleared.
    pub fn chunk_revisions(&self) -> impl Iterator<Item = DirtyTileChunk> + '_ {
        self.chunks
            .iter()
            .filter(|(_, chunk)| chunk.cell_count != 0)
            .map(|(&coord, chunk)| DirtyTileChunk {
                coord,
                revision: chunk.revision,
            })
    }

    pub fn clear_dirty_chunks(&mut self) {
        self.chunks.retain(|_, chunk| {
            chunk.dirty = false;
            chunk.cell_count != 0
        });
    }

    fn mark_dirty(&mut self, coord: TileChunkCoord) -> &mut TileChunkState {
        let revision = self.next_dirty_revision;
        self.next_dirty_revision = self.next_dirty_revision.saturating_add(1);
        let chunk = self.chunks.entry(coord).or_default();
        chunk.revision = revision;
        chunk.dirty = true;
        chunk
    }
}

impl Default for Tilemap {
    fn default() -> Self {
        Self::new(DEFAULT_TILE_SIZE)
    }
}

#[cfg(all(test, feature = "tilemap-source-hydration"))]
#[test]
fn resolved_tileset_uses_hydrated_visual_without_asset_storage() {
    let mut map = Tilemap::new(Vec2::ONE);
    let visual = TileSet::new(Vec2::splat(8.)).with_tint(Color::GREEN);
    map.set_authored_tileset(visual.clone());
    assert_eq!(map.resolved_tileset(None), Some(&visual));
}
