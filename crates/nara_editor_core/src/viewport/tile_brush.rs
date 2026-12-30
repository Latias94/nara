//! Row-major tile editing in the authored map's local coordinate system.

use super::{TileBrushMode, WorldPoint};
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
mod tests {
    use super::*;
    use crate::{DocumentWorkspace, EditorDocument, EditorRegistry};
    use nara_scene::authoring::{SceneDocument, SceneEntity, builtin_component_schemas};
    fn apply_autotile_cell(
        map: &mut TilemapSource,
        target: usize,
        base: u16,
        limit: u16,
        erase: bool,
    ) -> bool {
        nara_asset::tilemap::resolve_cardinal_block_cell(
            &mut map.cells.0,
            map.width as usize,
            target,
            base,
            limit,
            erase,
        )
    }

    fn map() -> TilemapSource {
        TilemapSource {
            projection: Default::default(),
            tileset: nara_asset::AssetProductRef::primary(
                "ac46193e-2e80-4a44-934a-000000000011".parse().unwrap(),
            ),
            tile_size: Vec2::new(4., 8.),
            width: 5,
            height: 3,
            origin_x: -2,
            origin_y: 1,
            layer: -2,
            cells: nara_reflect::PackedU16(vec![0; 15]),
        }
    }
    fn fixture(tilemap: bool) -> (DocumentWorkspace, DocumentId, tempfile::TempDir) {
        fixture_with_map(tilemap.then(map))
    }

    fn fixture_with_map(
        tilemap: Option<TilemapSource>,
    ) -> (DocumentWorkspace, DocumentId, tempfile::TempDir) {
        let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let mut row = SceneEntity::new(
            "fc46193e-2e80-4a44-934a-000000000001".parse().unwrap(),
            "Deck",
        );
        if let Some(source) = tilemap {
            row.set(&source).unwrap();
        }
        let id = row.id;
        scene.entities.push(row);
        let registry =
            EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap();
        let mut ws = DocumentWorkspace::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.scene.ron");
        scene.write(&path).unwrap();
        let doc = ws
            .open_scene(EditorSession::new(
                EditorDocument::open(&path).unwrap(),
                registry,
            ))
            .unwrap();
        ws.selection_mut(doc).unwrap().replace([id]);
        (ws, doc, dir)
    }
    #[test]
    fn fill_respects_edges_diagonals_and_existing_values() {
        let mut grid = map();
        grid.cells.0 = vec![1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 1];
        assert_eq!(flood_fill_tilemap(&mut grid, 0, 0), [0, 5, 1]);
        assert_eq!(grid.cells.0, [0, 0, 0, 1, 1, 0, 0, 1, 1, 1, 0, 1, 1, 1, 1]);
        assert!(flood_fill_tilemap(&mut grid, 0, 0).is_empty());
    }

    #[test]
    fn fill_and_secondary_fill_are_single_seed_single_history_edits() {
        let (mut ws, id, _dir) = fixture(true);
        let brush = TileBrushState {
            active_tile: 3,
            mode: TileBrushMode::FloodFill,
        };
        let cells =
            |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
        for (erase, old, new) in [(false, 0, 4), (true, 4, 0)] {
            let mut stroke = TileStroke::begin_with_erase(&mut ws, id, brush, Some(4), erase)
                .unwrap()
                .unwrap();
            assert!(!stroke.sample(&mut ws, Some((5, 0))).unwrap());
            assert!(stroke.sample(&mut ws, Some((4, 2))).unwrap());
            assert!(!stroke.sample(&mut ws, Some((0, 0))).unwrap());
            assert!(stroke.finish(&mut ws, true).unwrap());
            assert_eq!(cells(&ws), vec![new; 15]);
            assert!(ws.undo(id).unwrap());
            assert_eq!(cells(&ws), vec![old; 15]);
            assert!(ws.redo(id).unwrap());
            assert_eq!(cells(&ws), vec![new; 15]);
        }
        let mut same = TileStroke::begin_with_erase(&mut ws, id, brush, None, true)
            .unwrap()
            .unwrap();
        assert!(!same.sample(&mut ws, Some((0, 0))).unwrap());
        assert!(!same.finish(&mut ws, true).unwrap());
        assert_eq!(ws.undo_status(id).depth, 2);
    }

    fn terrain_tileset() -> TileSetAsset {
        use nara_asset::tilemap::{
            TileAtlasLayout, TileAutotileRule, TileDefinition, TileNeighborMatch,
            TileRuleCandidate, TileRuleNeighbors, TileTerrain,
        };
        let mut tileset = TileSetAsset {
            auto_layers: vec![],
            animations: Vec::new(),
            image: map().tileset.source_id(),
            maps: Default::default(),
            layout: TileAtlasLayout::grid(Vec2::splat(8.), 5, 1),
            sampler: Default::default(),
            tiles: vec![TileDefinition::default(); 5],
            terrains: vec![
                TileTerrain {
                    group_mask: Default::default(),
                    collision: Default::default(),
                    name: "Rock".into(),
                    default_tile: TileIndex(0),
                },
                TileTerrain {
                    group_mask: Default::default(),
                    collision: Default::default(),
                    name: "Sand".into(),
                    default_tile: TileIndex(3),
                },
            ],
            rules: Vec::new(),
        };
        for diagonal in [1, 3, 5, 7] {
            let mut mask = [TileNeighborMatch::Any; 8];
            mask[diagonal] = TileNeighborMatch::DifferentTerrain;
            tileset.rules.push(TileAutotileRule {
                layer: 0,
                chance: 10_000,
                symmetry: Default::default(),
                extra_neighbors: vec![],
                dual_corners: None,
                terrain: TileTerrainId(0),
                priority: 1,
                neighbors: TileRuleNeighbors::new(mask),
                candidates: vec![
                    TileRuleCandidate {
                        transform: Default::default(),
                        tile: TileIndex(1),
                        weight: 1,
                    },
                    TileRuleCandidate {
                        transform: Default::default(),
                        tile: TileIndex(2),
                        weight: 2,
                    },
                ],
            });
        }
        tileset
    }

    #[test]
    fn rule_strokes_match_full_grid_in_preview_history_and_reopened_scene() {
        let tileset = terrain_tileset();
        let mut source = map();
        source.height = 5;
        let resolve = |cells: &[Option<TileTerrainId>]| {
            tileset
                .resolve_terrain_grid(cells, 5, 5, (source.origin_x, source.origin_y), 0)
                .unwrap()
                .into_iter()
                .map(|tile| tile.map_or(0, |id| id.tile.0 as u16 + 1))
                .collect::<Vec<_>>()
        };
        let rock = Some(TileTerrainId(0));
        let mut terrain = vec![rock; 25];
        terrain[12] = None;
        source.cells.0 = resolve(&terrain);
        let (mut ws, id, _dir) = fixture_with_map(Some(source.clone()));
        let preview =
            |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
        for (active_tile, erase, points, indices) in [
            (2, false, vec![(2, 2)], vec![12]),
            (0, true, vec![(2, 2)], vec![12]),
            (0, true, vec![(0, 0), (4, 0)], vec![0, 1, 2, 3, 4]),
            (0, false, vec![(4, 0), (0, 0)], vec![0, 1, 2, 3, 4]),
            (3, false, vec![(4, 4)], vec![24]),
            (1, false, vec![(4, 4)], vec![24]),
        ] {
            let before = resolve(&terrain);
            let depth = ws.undo_status(id).depth;
            let brush = TileBrushState {
                active_tile,
                mode: TileBrushMode::Auto,
            };
            let mut stroke = TileStroke::begin_auto(&mut ws, id, brush, tileset.clone(), erase)
                .unwrap()
                .unwrap();
            assert!(!stroke.sample(&mut ws, Some((5, 5))).unwrap());
            for point in points {
                assert!(stroke.sample(&mut ws, Some(point)).unwrap());
            }
            for index in indices {
                terrain[index] = if erase {
                    None
                } else if active_tile == 3 {
                    Some(TileTerrainId(1))
                } else {
                    rock
                };
            }
            let expected = resolve(&terrain);
            if active_tile == 2 {
                for index in [6, 8, 16, 18] {
                    assert_ne!(before[index], expected[index]);
                }
            }
            assert_eq!(preview(&ws), expected);
            assert!(stroke.finish(&mut ws, true).unwrap());
            assert_eq!(ws.undo_status(id).depth, depth + 1);
            assert!(ws.undo(id).unwrap());
            assert_eq!(preview(&ws), before);
            assert!(ws.redo(id).unwrap());
            assert_eq!(preview(&ws), expected);
            ws.save(id).unwrap();
            let path = ws.session(id).unwrap().document().path().unwrap();
            let reopened = EditorDocument::open(path).unwrap();
            let saved = reopened.scene().entities[0]
                .typed::<TilemapSource>()
                .unwrap()
                .unwrap();
            assert_eq!(saved.cells.0, expected);
            let saved_intent = reopened.scene().entities[0]
                .typed::<TilemapTerrainIntent>()
                .unwrap()
                .unwrap();
            assert_eq!(
                saved_intent,
                TilemapTerrainIntent::from_terrains(0, &terrain)
            );
        }
    }

    #[test]
    fn rule_brush_preserves_manual_tiles_and_only_writes_the_ring() {
        let mut source = map();
        source.height = 5;
        source.cells.0 = vec![1; 25];
        source.cells.0[6] = 5;
        let original = source.clone();
        let brush = TerrainBrush::new(terrain_tileset(), 0, true).unwrap();
        let mut intent = brush.bootstrap_intent(&source);
        assert!(
            brush
                .apply(&mut source, &mut intent, (2, 2), (2, 2))
                .unwrap()
        );
        assert_eq!(source.cells.0[6], 5);
        assert_eq!(intent.terrain_at(6), None);
        assert_eq!(intent.terrain_at(12), None);
        for i in 0..25 {
            if !(1..=3).contains(&(i % 5)) || !(1..=3).contains(&(i / 5)) {
                assert_eq!(source.cells.0[i], original.cells.0[i]);
            }
        }
    }

    #[test]
    fn cardinal_runs_junctions_and_small_tilesets() {
        let mut grid = map();
        for (i, mask) in [(7, 0), (6, 8), (8, 10), (12, 11), (2, 15)] {
            assert!(apply_autotile_cell(&mut grid, i, 17, 32, false));
            assert_eq!(grid.cells.0[7], 17 + mask);
        }
        assert_eq!([grid.cells.0[2], grid.cells.0[12]], [18, 21]);
        for i in [6, 8] {
            assert!(apply_autotile_cell(&mut grid, i, 17, 32, true));
        }
        assert_eq!(grid.cells.0[7], 17 + 5);
        assert!(apply_autotile_cell(&mut grid, 7, 17, 32, true));
        assert_eq!(
            [grid.cells.0[2], grid.cells.0[7], grid.cells.0[12]],
            [17, 0, 17]
        );
        for i in [6, 7, 8] {
            apply_autotile_cell(&mut grid, i, 1, 2, false);
        }
        assert_eq!(&grid.cells.0[6..9], &[2, 2, 2]);
        assert_eq!(grid.cells.0[12], 17);
    }

    #[test]
    fn autotile_drag_and_erase_restore_every_neighbor_together() {
        let (mut ws, id, _dir) = fixture(true);
        let brush = TileBrushState {
            mode: TileBrushMode::Auto,
            ..Default::default()
        };
        let cells =
            |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
        for (erase, expected) in [(false, [3, 11, 11, 11, 9]), (true, [3, 9, 0, 3, 9])] {
            let before = cells(&ws);
            let mut stroke = TileStroke::begin_with_erase(&mut ws, id, brush, Some(16), erase)
                .unwrap()
                .unwrap();
            let xs = if erase { [2, 2, 2] } else { [0, 1, 4] };
            for x in xs {
                stroke.sample(&mut ws, Some((x, 1))).unwrap();
            }
            assert!(stroke.finish(&mut ws, true).unwrap());
            let after = cells(&ws);
            assert_eq!(&after[5..10], &expected);
            assert!(ws.undo(id).unwrap());
            assert_eq!(cells(&ws), before);
            assert!(ws.redo(id).unwrap());
            assert_eq!(cells(&ws), after);
        }
    }

    #[test]
    fn rotated_scaled_negative_origin_and_half_open_edges() {
        let a = Affine2::from_cols(Vec2::new(0., -2.), Vec2::new(-3., 0.), Vec2::new(50., 12.));
        let grid = TileGrid::new(&map(), a).unwrap();
        let cell = |x, y| grid.cell(WorldPoint(a.transform_point2(Vec2::new(x, y))));
        assert_eq!(cell(-8., 8.), Some((0, 0)));
        assert_eq!(cell(11., 31.), Some((4, 2)));
        assert_eq!(cell(12., 8.), None);
        assert_eq!(cell(-8., 32.), None);
        assert_eq!(cell(-8.1, 8.), None);
        assert_eq!(cell(f32::NAN, 0.), None);
        assert_eq!(
            grid.quad((0, 0)).unwrap()[2],
            a.transform_point2(Vec2::new(-4., 16.))
        );
        assert!(TileGrid::new(&map(), Affine2::from_scale(Vec2::X)).is_none());
    }
    #[test]
    fn fast_drags_coalesce_and_retrace_without_losing_originals() {
        let (mut ws, id, _dir) = fixture(true);
        let cells =
            |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
        let mut paint = TileStroke::begin(
            &mut ws,
            id,
            TileBrushState {
                active_tile: 999,
                mode: TileBrushMode::Paint,
            },
            Some(2),
        )
        .unwrap()
        .unwrap();
        for p in [(0, 0), (4, 2), (4, 0), (4, 2)] {
            paint.sample(&mut ws, Some(p)).unwrap();
        }

        let painted = cells(&ws);
        assert_eq!(painted, vec![2, 0, 0, 0, 2, 0, 2, 2, 0, 2, 0, 0, 0, 2, 2]);
        assert!(paint.finish(&mut ws, true).unwrap());
        assert!(ws.session(id).unwrap().is_dirty());
        assert_eq!(ws.session(id).unwrap().history_window(5).0, ["Paint Tiles"]);
        assert!(ws.undo(id).unwrap());
        assert_eq!(cells(&ws), vec![0; 15]);
        assert!(!ws.undo(id).unwrap());
        assert!(ws.redo(id).unwrap());
        assert_eq!(cells(&ws), painted);
        let mut same = TileStroke::begin(
            &mut ws,
            id,
            TileBrushState {
                active_tile: 1,
                mode: TileBrushMode::Paint,
            },
            Some(2),
        )
        .unwrap()
        .unwrap();
        assert!(!same.sample(&mut ws, Some((0, 0))).unwrap());
        assert!(!same.finish(&mut ws, true).unwrap());
        let erase = TileBrushState {
            mode: TileBrushMode::Erase,
            ..Default::default()
        };
        for commit in [false, true] {
            let mut stroke = TileStroke::begin(&mut ws, id, erase, None)
                .unwrap()
                .unwrap();
            for p in [(4, 2), (4, 0)] {
                stroke.sample(&mut ws, Some(p)).unwrap();
            }
            assert_eq!(cells(&ws)[9], 0);
            assert_eq!(stroke.finish(&mut ws, commit).unwrap(), commit);
            if commit {
                assert!(ws.undo(id).unwrap());
            }
            assert_eq!(cells(&ws), painted);
        }
    }
    #[test]
    fn no_op_and_non_map_selection_leave_history_clean() {
        for valid in [false, true] {
            let (mut ws, id, _dir) = fixture(valid);
            let stroke = TileStroke::begin(
                &mut ws,
                id,
                TileBrushState {
                    mode: TileBrushMode::Erase,
                    ..Default::default()
                },
                None,
            )
            .unwrap();
            assert_eq!(stroke.is_some(), valid);
            if let Some(mut stroke) = stroke {
                assert!(!stroke.sample(&mut ws, Some((0, 0))).unwrap());
                assert!(!stroke.finish(&mut ws, true).unwrap());
            }
            assert!(!ws.session(id).unwrap().is_dirty());
            assert!(!ws.undo(id).unwrap());
        }
    }

    #[test]
    fn redo_after_disk_reload_preserves_untouched_cells_and_undo_restores_disk_values() {
        let (mut ws, id, _dir) = fixture(true);
        let mut stroke = TileStroke::begin(&mut ws, id, TileBrushState::default(), Some(3))
            .unwrap()
            .unwrap();
        stroke.sample(&mut ws, Some((0, 0))).unwrap();
        stroke.finish(&mut ws, true).unwrap();
        ws.undo(id).unwrap();
        let document = ws.session(id).unwrap().document();
        let mut disk = document.scene().clone();
        let mut source = map();
        source.cells.0[..2].copy_from_slice(&[2, 3]);
        disk.entities[0].set(&source).unwrap();
        disk.write(document.path().unwrap()).unwrap();
        assert!(ws.reload_document(id).unwrap());
        assert!(ws.redo(id).unwrap());
        let cells =
            |ws: &DocumentWorkspace| selected_tilemap(ws.session(id).unwrap()).unwrap().1.cells.0;
        assert_eq!(&cells(&ws)[..2], &[1, 3]);
        assert!(ws.undo(id).unwrap());
        assert_eq!(&cells(&ws)[..2], &[2, 3]);
    }
}
