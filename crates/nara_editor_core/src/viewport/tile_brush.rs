//! Row-major tile editing in the authored map's local coordinate system.

use super::{TileBrushMode, WorldPoint};
use crate::tools::{EditorTool, ToolActionOutcome};
use crate::{DocumentWorkspaceEdit, EditorCommand, EditorError, EditorSession, GizmoLease};
use nara_asset::tilemap::{
    TILE_NEIGHBOR_OFFSETS, TileIndex, TileSetAsset, TileSetAssetError, TileTerrainId,
    cardinal_autotile_mask, cardinal_block_edits,
};
use nara_core::{Affine2, DocumentId, EntityUuid, Vec2};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{
    authoring::SceneComponent,
    components::{TileOrientations, TilemapSource, TilemapTerrainIntent},
};

type Cell = (u32, u32);

#[derive(Default, Clone, Copy, Debug)]
pub struct TileBrushState {
    pub active_tile: u32,
    pub mode: TileBrushMode,
}

impl TileBrushState {
    pub fn clamp(&mut self, count: Option<usize>) {
        let limit = count.unwrap_or(usize::MAX).min(u16::MAX as usize);
        self.active_tile = self.active_tile.min(limit.saturating_sub(1) as u32);
    }
}

fn selected_tilemap_with_intent(
    session: &EditorSession,
) -> Option<(EntityUuid, TilemapSource, Option<TilemapTerrainIntent>)> {
    let [entity] = session.selection().entities() else {
        return None;
    };
    let row = session
        .preview_scene()
        .entities
        .iter()
        .find(|row| row.id == *entity)?;
    let map = row.typed::<TilemapSource>().ok()??;
    map.validate().ok()?;
    // Paint only IDs. The separate orientation plane survives fills, erases and undo.
    if let Some(plane) = row.typed::<TileOrientations>().ok()? {
        plane.validate_for(&map).ok()?;
    }
    let intent = row.typed::<TilemapTerrainIntent>().ok()?;
    if let Some(intent) = &intent {
        intent.validate_for(&map).ok()?;
    }
    Some((*entity, map, intent))
}

pub fn selected_tilemap(session: &EditorSession) -> Option<(EntityUuid, TilemapSource)> {
    selected_tilemap_with_intent(session).map(|(entity, map, _)| (entity, map))
}

#[derive(Clone, Copy, Debug)]
pub struct TileGrid {
    affine: Affine2,
    size: Vec2,
    origin: (i32, i32),
    extent: Cell,
}

impl TileGrid {
    /// The affine includes all ancestors. Cell (0, 0) starts at the authored origin.
    pub fn new(map: &TilemapSource, affine: Affine2) -> Option<Self> {
        map.validate().ok()?;
        let grid = Self {
            affine,
            size: map.tile_size,
            origin: (map.origin_x, map.origin_y),
            extent: (map.width, map.height),
        };
        (affine.is_finite() && grid.determinant() != 0.).then_some(grid)
    }

    fn determinant(self) -> f64 {
        self.affine
            .matrix2
            .x_axis
            .as_dvec2()
            .perp_dot(self.affine.matrix2.y_axis.as_dvec2())
    }

    /// Match Tilemap::world_to_tile, including f64 inversion and half-open edges.
    pub fn cell(self, point: WorldPoint) -> Option<Cell> {
        let delta = point.0.as_dvec2() - self.affine.translation.as_dvec2();
        let det = self.determinant();
        let x = delta.perp_dot(self.affine.matrix2.y_axis.as_dvec2()) / det;
        let y = self.affine.matrix2.x_axis.as_dvec2().perp_dot(delta) / det;
        let x = (x / f64::from(self.size.x)).floor() - f64::from(self.origin.0);
        let y = (y / f64::from(self.size.y)).floor() - f64::from(self.origin.1);
        ((0.0..f64::from(self.extent.0)).contains(&x)
            && (0.0..f64::from(self.extent.1)).contains(&y))
        .then_some((x as u32, y as u32))
    }

    pub fn quad(self, (x, y): Cell) -> Option<[Vec2; 4]> {
        if x >= self.extent.0 || y >= self.extent.1 {
            return None;
        }
        let base = Vec2::new(
            (i64::from(self.origin.0) + i64::from(x)) as f32,
            (i64::from(self.origin.1) + i64::from(y)) as f32,
        );
        let corners = [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]
            .map(|offset| self.affine.transform_point2((base + offset) * self.size));
        corners.iter().all(|p| p.is_finite()).then_some(corners)
    }
}

// Rows grow along local +Y (north). Never wrap east/west across row boundaries.
fn neighbors(i: usize, width: usize, len: usize) -> [Option<usize>; 4] {
    [
        i.checked_add(width).filter(|&n| n < len),
        (!(i + 1).is_multiple_of(width)).then_some(i + 1),
        i.checked_sub(width),
        (!i.is_multiple_of(width)).then(|| i - 1),
    ]
}

// The caller validates the packed map and seed. Marking on enqueue bounds the
// queue to one entry per cell and lets it double as the sparse Undo patch.
fn flood_fill_tilemap(map: &mut TilemapSource, seed: usize, value: u16) -> Vec<usize> {
    let cells = &mut map.cells.0;
    let old = cells[seed];
    if old == value {
        return Vec::new();
    }
    cells[seed] = value;
    let mut queue = vec![seed];
    let mut cursor = 0;
    while cursor < queue.len() {
        let adjacent = neighbors(queue[cursor], map.width as usize, cells.len());
        for i in adjacent.into_iter().flatten() {
            if cells[i] == old {
                cells[i] = value;
                queue.push(i);
            }
        }
        cursor += 1;
    }
    queue
}

pub const fn autotile_mask(north: bool, east: bool, south: bool, west: bool) -> u8 {
    cardinal_autotile_mask(north, east, south, west)
}

struct TerrainBrush {
    tileset: TileSetAsset,
    owners: Vec<Option<TileTerrainId>>,
    paint: Option<TileTerrainId>,
}

impl TerrainBrush {
    fn build_owners(tileset: &TileSetAsset) -> Result<Vec<Option<TileTerrainId>>, EditorError> {
        // Fallback map used to resolve `active_tile` selections in `begin_auto` and bootstrap
        // legacy scenes that do not yet persist a `TilemapTerrainIntent` component.
        let mut owners = vec![None; tileset.tiles.len() + 1];
        let mut register = |tile: TileIndex, terrain| -> Result<(), TileSetAssetError> {
            owners
                .get_mut(tile.0 as usize + 1)
                .ok_or(TileSetAssetError::InvalidTerrainTile(tile))?
                .get_or_insert(terrain);
            Ok(())
        };
        for (index, terrain) in tileset.terrains.iter().enumerate() {
            register(terrain.default_tile, TileTerrainId(index as u16))?;
        }
        for rule in &tileset.rules {
            for candidate in &rule.candidates {
                register(candidate.tile, rule.terrain)?;
            }
        }
        Ok(owners)
    }

    fn new(tileset: TileSetAsset, active: u32, erase: bool) -> Result<Self, EditorError> {
        let owners = Self::build_owners(&tileset)?;
        let paint = if erase {
            None
        } else {
            Some(
                owners
                    .get(active as usize + 1)
                    .copied()
                    .flatten()
                    .ok_or(EditorError::MissingTileTerrain(active))?,
            )
        };
        Ok(Self {
            tileset,
            owners,
            paint,
        })
    }

    fn with_terrain(
        tileset: TileSetAsset,
        paint: Option<TileTerrainId>,
    ) -> Result<Self, EditorError> {
        if let Some(id) = paint
            && usize::from(id.0) >= tileset.terrains.len()
        {
            return Err(TileSetAssetError::UnknownTerrain(id).into());
        }
        let owners = Self::build_owners(&tileset)?;
        Ok(Self {
            tileset,
            owners,
            paint,
        })
    }

    fn bootstrap_intent(&self, map: &TilemapSource) -> TilemapTerrainIntent {
        let mut intent = TilemapTerrainIntent::for_map(map, 0);
        for (index, &tile) in map.cells.0.iter().enumerate() {
            if let Some(terrain) = self.owners.get(usize::from(tile)).copied().flatten() {
                intent.set_terrain(index, Some(terrain));
            }
        }
        intent
    }

    fn apply(
        &self,
        map: &mut TilemapSource,
        intent: &mut TilemapTerrainIntent,
        start: Cell,
        end: Cell,
    ) -> Result<bool, EditorError> {
        let mut changed = false;
        let mut edits = Vec::new();
        line(start, end, |(x, y)| {
            let i = y as usize * map.width as usize + x as usize;
            changed |= intent.terrain_at(i) != self.paint;
            intent.set_terrain(i, self.paint);
            if self.paint.is_none() {
                changed |= map.cells.0[i] != 0;
                map.cells.0[i] = 0;
            }
            edits.push(i);
        });
        Ok(resolve_owned_neighbors(map, intent, &self.tileset, &edits)? || changed)
    }
}

// Resolve from the final intent plane, including diagonal neighbors across the stroke boundary.
fn resolve_owned_neighbors(
    map: &mut TilemapSource,
    intent: &TilemapTerrainIntent,
    tileset: &TileSetAsset,
    edits: &[usize],
) -> Result<bool, EditorError> {
    let width = map.width as usize;
    let height = map.height as usize;
    let adjacent = |i: usize| {
        TILE_NEIGHBOR_OFFSETS.map(|(dx, dy)| {
            let x = (i % width).checked_add_signed(dx as isize)?;
            let y = (i / width).checked_add_signed(dy as isize)?;
            (x < width && y < height).then(|| y * width + x)
        })
    };
    let mut affected = std::collections::BTreeSet::new();
    for &i in edits {
        for j in std::iter::once(i).chain(adjacent(i).into_iter().flatten()) {
            if let Some(terrain) = intent.terrain_at(j) {
                affected.insert((j, terrain));
            }
        }
    }
    let rules = tileset.rule_lookup()?;
    let mut changed = false;
    for (i, terrain) in affected {
        let neighbors = adjacent(i).map(|j| j.and_then(|j| intent.terrain_at(j)));
        let coord = map.cell_coordinates(i).ok_or(EditorError::StaleGesture)?;
        let tile = rules
            .resolve_rule_tile_at(terrain, neighbors, coord, intent.seed)
            .ok_or(TileSetAssetError::UnknownTerrain(terrain))?
            .tile;
        let value = tile
            .raw()
            .checked_add(1)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or(TileSetAssetError::InvalidTerrainTile(tile))?;
        changed |= map.cells.0[i] != value;
        map.cells.0[i] = value;
    }
    Ok(changed)
}

#[must_use = "finish the stroke to commit or cancel the gesture"]
pub struct TileStroke {
    document: DocumentId,
    entity: EntityUuid,
    lease: GizmoLease,
    mode: TileBrushMode,
    base: u16,
    limit: u16,
    value: u16,
    last: Option<Cell>,
    terrain: Option<TerrainBrush>,
    manual_tileset: Option<TileSetAsset>,
}

impl TileStroke {
    pub fn begin<'a>(
        documents: impl Into<DocumentWorkspaceEdit<'a>>,
        document: DocumentId,
        brush: TileBrushState,
        count: Option<usize>,
    ) -> Result<Option<Self>, EditorError> {
        Self::begin_with_erase(documents, document, brush, count, false)
    }

    /// Freeze terrain rules for manual edits so removing ownership also repairs connectors.
    pub fn begin_with_tileset<'a>(
        documents: impl Into<DocumentWorkspaceEdit<'a>>,
        document: DocumentId,
        brush: TileBrushState,
        tileset: TileSetAsset,
        erase: bool,
    ) -> Result<Option<Self>, EditorError> {
        if brush.mode == TileBrushMode::Auto {
            return Self::begin_auto(documents, document, brush, tileset, erase);
        }
        let mut stroke =
            Self::begin_with_erase(documents, document, brush, Some(tileset.tiles.len()), erase)?;
        if let Some(stroke) = &mut stroke
            && !tileset.terrains.is_empty()
        {
            stroke.manual_tileset = Some(tileset);
        }
        Ok(stroke)
    }

    /// Freeze the preview tileset for the entire gesture, including quick erase.
    pub fn begin_auto<'a>(
        documents: impl Into<DocumentWorkspaceEdit<'a>>,
        document: DocumentId,
        mut brush: TileBrushState,
        tileset: TileSetAsset,
        erase: bool,
    ) -> Result<Option<Self>, EditorError> {
        brush.mode = TileBrushMode::Auto;
        let count = Some(tileset.tiles.len());
        brush.clamp(count);
        let terrain = if tileset.rules.is_empty() {
            None
        } else {
            Some(TerrainBrush::new(tileset, brush.active_tile, erase)?)
        };
        let mut stroke = Self::begin_with_erase(documents, document, brush, count, erase)?;
        if let Some(stroke) = &mut stroke {
            stroke.terrain = terrain;
        }
        Ok(stroke)
    }

    /// Begins an autotile gesture targeting an explicit terrain ID (or erasing terrain),
    /// preserving terrain intent even when distinct terrains share default or candidate tiles.
    pub fn begin_terrain<'a>(
        documents: impl Into<DocumentWorkspaceEdit<'a>>,
        document: DocumentId,
        tileset: TileSetAsset,
        terrain: Option<TileTerrainId>,
    ) -> Result<Option<Self>, EditorError> {
        let count = Some(tileset.tiles.len());
        let erase = terrain.is_none();
        let active_tile = match terrain {
            Some(id) => {
                tileset
                    .terrains
                    .get(usize::from(id.0))
                    .ok_or(TileSetAssetError::UnknownTerrain(id))?
                    .default_tile
                    .0
            }
            None => 0,
        };
        let brush = TileBrushState {
            active_tile,
            mode: TileBrushMode::Auto,
        };
        let terrain_brush = TerrainBrush::with_terrain(tileset, terrain)?;
        let mut stroke = Self::begin_with_erase(documents, document, brush, count, erase)?;
        if let Some(stroke) = &mut stroke {
            stroke.terrain = Some(terrain_brush);
        }
        Ok(stroke)
    }

    /// Secondary input erases with the current tool, including fill and autotile.
    pub fn begin_with_erase<'a>(
        documents: impl Into<DocumentWorkspaceEdit<'a>>,
        document: DocumentId,
        mut brush: TileBrushState,
        count: Option<usize>,
        quick_erase: bool,
    ) -> Result<Option<Self>, EditorError> {
        let mut documents = documents.into();
        let Some((entity, _)) = selected_tilemap(documents.session(document)?) else {
            return Ok(None);
        };
        let erase = quick_erase || brush.mode == TileBrushMode::Erase;
        if count == Some(0) && !erase {
            return Ok(None);
        }
        brush.clamp(count);
        let base = brush.active_tile as u16 + 1;
        let lease = documents.begin_gizmo_gesture(document, [entity])?;
        Ok(Some(Self {
            document,
            entity,
            lease,
            mode: brush.mode,
            base,
            limit: count.unwrap_or(usize::MAX).min(u16::MAX as usize) as u16,
            value: if erase { 0 } else { base },
            last: None,
            terrain: None,
            manual_tileset: None,
        }))
    }

    pub fn erasing(&self) -> bool {
        self.value == 0
    }

    pub fn sample<'a>(
        &mut self,
        documents: impl Into<DocumentWorkspaceEdit<'a>>,
        cell: Option<Cell>,
    ) -> Result<bool, EditorError> {
        if self.last == cell || (self.mode == TileBrushMode::FloodFill && self.last.is_some()) {
            return Ok(false);
        }
        let mut documents = documents.into();
        let Some((entity, mut map, intent)) =
            selected_tilemap_with_intent(documents.session(self.document)?)
        else {
            return Err(EditorError::StaleGesture);
        };
        if entity != self.entity {
            return Err(EditorError::StaleGesture);
        }
        let Some(end) = cell.filter(|&(x, y)| x < map.width && y < map.height) else {
            self.last = None;
            return Ok(false);
        };
        let width = map.width as usize;
        let index = |(x, y): Cell| y as usize * width + x as usize;
        let mut edits = Vec::new();
        let mut retiled = false;
        let mut updated_intent = None;
        if let Some(terrain) = &self.terrain {
            let mut next_intent = intent.unwrap_or_else(|| terrain.bootstrap_intent(&map));
            retiled = terrain.apply(&mut map, &mut next_intent, self.last.unwrap_or(end), end)?;
            if retiled {
                updated_intent = Some(next_intent);
            }
        } else {
            if self.mode == TileBrushMode::FloodFill {
                edits = flood_fill_tilemap(&mut map, index(end), self.value);
            } else {
                line(self.last.unwrap_or(end), end, |cell| {
                    let i = index(cell);
                    if self.mode == TileBrushMode::Auto {
                        edits.extend(
                            cardinal_block_edits(
                                &mut map.cells.0,
                                width,
                                i,
                                self.base,
                                self.limit,
                                self.erasing(),
                            )
                            .into_iter()
                            .flatten(),
                        );
                    } else if map.cells.0[i] != self.value {
                        edits.push(i);
                        map.cells.0[i] = self.value;
                    }
                });
                retiled = self.mode == TileBrushMode::Auto && !edits.is_empty();
            }
            if let Some(mut next) = intent {
                let mut cleared = Vec::new();
                for &i in &edits {
                    if next.terrain_at(i).is_some() {
                        next.set_terrain(i, None);
                        cleared.push(i);
                    }
                }
                if !cleared.is_empty() {
                    if let Some(tileset) = &self.manual_tileset {
                        resolve_owned_neighbors(&mut map, &next, tileset, &cleared)?;
                    }
                    updated_intent = Some(next);
                }
            }
        }
        if edits.is_empty() && !retiled && updated_intent.is_none() {
            self.last = Some(end);
            return Ok(false);
        }
        let map_component = ComponentTypeId::new(TilemapSource::COMPONENT_ID);
        if !retiled
            && updated_intent.is_none()
            && documents.paint_local_cells(
                self.document,
                &self.lease,
                entity,
                self.value,
                &edits,
            )?
        {
            self.last = Some(end);
            return Ok(true);
        }
        let map_version = documents
            .session(self.document)?
            .registry()
            .editable(&map_component)?
            .version();
        let set_map = EditorCommand::SetComponent {
            entities: vec![entity],
            component: map_component,
            value: SceneComponent::known(map_version, map.encode_component()?),
        };
        let command = if let Some(intent) = updated_intent {
            let intent_component = ComponentTypeId::new(TilemapTerrainIntent::COMPONENT_ID);
            let intent_version = documents
                .session(self.document)?
                .registry()
                .editable(&intent_component)?
                .version();
            EditorCommand::Batch(vec![
                set_map,
                EditorCommand::SetComponent {
                    entities: vec![entity],
                    component: intent_component,
                    value: SceneComponent::known(intent_version, intent.encode_component()?),
                },
            ])
        } else {
            set_map
        };
        let changed = documents.apply_gesture(self.document, self.lease.gesture(), command)?;

        self.last = Some(end);
        Ok(changed)
    }

    pub fn finish<'a>(
        self,
        documents: impl Into<DocumentWorkspaceEdit<'a>>,
        commit: bool,
    ) -> Result<bool, EditorError> {
        let mut documents = documents.into();
        let owner = self.lease.gesture();
        if commit {
            match documents.end_gesture(self.document, owner) {
                Ok(changed) => return Ok(changed),
                Err(error) => {
                    documents.cancel_gesture(self.document, owner)?;
                    return Err(error);
                }
            }
        }
        documents.cancel_gesture(self.document, owner)?;
        Ok(false)
    }
}

impl EditorTool for TileStroke {
    type Context<'a> = DocumentWorkspaceEdit<'a>;
    type Input = Option<Cell>;
    type Preview<'a> = bool;
    type Error = EditorError;

    /// Freeze the overlay's erase flag for the lifetime of the stroke.
    fn preview(&self) -> bool {
        self.erasing()
    }

    fn update_preview(
        &mut self,
        documents: Self::Context<'_>,
        cell: Self::Input,
    ) -> Result<ToolActionOutcome, EditorError> {
        self.sample(documents, cell).map(ToolActionOutcome::preview)
    }

    fn finish(
        self,
        documents: Self::Context<'_>,
        commit: bool,
    ) -> Result<ToolActionOutcome, EditorError> {
        self.finish(documents, commit)
            .map(|changed| ToolActionOutcome::finished(commit, changed))
    }
}

fn line(start: Cell, end: Cell, mut visit: impl FnMut(Cell)) {
    let (mut x, mut y) = (i64::from(start.0), i64::from(start.1));
    let (ex, ey) = (i64::from(end.0), i64::from(end.1));
    let (dx, dy) = ((ex - x).abs(), -(ey - y).abs());
    let (sx, sy) = ((ex - x).signum(), (ey - y).signum());
    let mut error = dx + dy;
    loop {
        visit((x as u32, y as u32));
        if (x, y) == (ex, ey) {
            break;
        }
        let twice = 2 * error;
        if twice >= dy {
            error += dy;
            x += sx;
        }
        if twice <= dx {
            error += dx;
            y += sy;
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
#[path = "../../tests/unit/viewport/tile_brush.rs"]
mod tests;
