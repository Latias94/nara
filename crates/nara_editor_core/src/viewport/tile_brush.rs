//! Row-major tile editing in the authored map's local coordinate system.

use super::WorldPoint;
use crate::{
    DocumentWorkspace, EditorCommand, EditorError, EditorSession, viewport_common::GizmoLease,
};
use nara_core::{Affine2, DocumentId, EntityUuid, Vec2};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{authoring::SceneComponent, components::TilemapSource};

type Cell = (u32, u32);

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileBrushMode {
    #[default]
    Paint,
    Erase,
    FloodFill,
    Autotile4Bit,
}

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

pub fn selected_tilemap(session: &EditorSession) -> Option<(EntityUuid, TilemapSource)> {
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
    Some((*entity, map))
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
    north as u8 | (east as u8) << 1 | (south as u8) << 2 | (west as u8) << 3
}

// Stored tile IDs are one-based. Only tiles in the selected block connect.
fn apply_autotile_cell(
    map: &mut TilemapSource,
    target: usize,
    base: u16,
    limit: u16,
    erase: bool,
) -> bool {
    let cells = &mut map.cells.0;
    let width = map.width as usize;
    let last = base.saturating_add(15).min(limit);
    let connects = |tile| (base..=last).contains(&tile);
    let original = cells[target];
    cells[target] = if erase { 0 } else { base };
    let mut changed = false;
    let adjacent = neighbors(target, width, cells.len());
    for i in std::iter::once(target).chain(adjacent.into_iter().flatten()) {
        if !connects(cells[i]) {
            continue;
        }
        let [n, e, s, w] = neighbors(i, width, cells.len())
            .map(|neighbor| neighbor.is_some_and(|j| connects(cells[j])));
        let mask = autotile_mask(n, e, s, w);
        let tile = base.saturating_add(u16::from(mask)).min(last);
        changed |= i != target && cells[i] != tile;
        cells[i] = tile;
    }
    changed || original != cells[target]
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
}

impl TileStroke {
    pub fn begin(
        documents: &mut DocumentWorkspace,
        document: DocumentId,
        brush: TileBrushState,
        count: Option<usize>,
    ) -> Result<Option<Self>, EditorError> {
        Self::begin_with_erase(documents, document, brush, count, false)
    }

    /// Secondary input erases with the current tool, including fill and autotile.
    pub fn begin_with_erase(
        documents: &mut DocumentWorkspace,
        document: DocumentId,
        mut brush: TileBrushState,
        count: Option<usize>,
        quick_erase: bool,
    ) -> Result<Option<Self>, EditorError> {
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
        }))
    }

    pub fn erasing(&self) -> bool {
        self.value == 0
    }

    pub fn sample(
        &mut self,
        documents: &mut DocumentWorkspace,
        cell: Option<Cell>,
    ) -> Result<bool, EditorError> {
        if self.last == cell || (self.mode == TileBrushMode::FloodFill && self.last.is_some()) {
            return Ok(false);
        }
        let Some((entity, mut map)) = selected_tilemap(documents.session(self.document)?) else {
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
        if self.mode == TileBrushMode::FloodFill {
            edits = flood_fill_tilemap(&mut map, index(end), self.value);
        } else {
            line(self.last.unwrap_or(end), end, |cell| {
                let i = index(cell);
                if self.mode == TileBrushMode::Autotile4Bit {
                    retiled |=
                        apply_autotile_cell(&mut map, i, self.base, self.limit, self.erasing());
                } else if map.cells.0[i] != self.value {
                    edits.push(i);
                    map.cells.0[i] = self.value;
                }
            });
        }
        if edits.is_empty() && !retiled {
            self.last = Some(end);
            return Ok(false);
        }
        let component = ComponentTypeId::new(TilemapSource::COMPONENT_ID);
        let version = documents
            .session(self.document)?
            .registry()
            .editable(&component)?
            .version();
        if !retiled
            && documents.paint_local_cells(
                self.document,
                &self.lease,
                entity,
                &map,
                self.value,
                &edits,
            )?
        {
            self.last = Some(end);
            return Ok(true);
        }
        let changed = documents.apply_gesture(
            self.document,
            self.lease.gesture(),
            EditorCommand::SetComponent {
                entities: vec![entity],
                component,
                value: SceneComponent::known(version, map.encode_component()?),
            },
        )?;

        self.last = Some(end);
        Ok(changed)
    }

    pub fn finish(
        self,
        documents: &mut DocumentWorkspace,
        commit: bool,
    ) -> Result<bool, EditorError> {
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
    use crate::{EditorDocument, EditorRegistry};
    use nara_scene::authoring::{SceneDocument, SceneEntity, builtin_component_schemas};
    fn map() -> TilemapSource {
        TilemapSource {
            tileset: "ac46193e-2e80-4a44-934a-000000000011".parse().unwrap(),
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
        let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let mut row = SceneEntity::new(
            "fc46193e-2e80-4a44-934a-000000000001".parse().unwrap(),
            "Deck",
        );
        if tilemap {
            row.set(&map()).unwrap();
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
            mode: TileBrushMode::Autotile4Bit,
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
