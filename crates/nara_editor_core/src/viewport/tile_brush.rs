//! Row-major tile editing in the authored map's local coordinate system.

use super::WorldPoint;
use crate::{
    DocumentWorkspace, EditorCommand, EditorError, EditorSession, viewport_common::GizmoLease,
};
use nara_core::{Affine2, DocumentId, EntityUuid, Vec2};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{authoring::SceneComponent, components::TilemapSource};

type Cell = (u32, u32);

#[derive(Default, Clone, Copy, Debug)]
pub struct TileBrushState {
    pub active_tile: u32,
    pub erase: bool,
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

#[must_use = "finish the stroke to commit or cancel the gesture"]
pub struct TileStroke {
    document: DocumentId,
    entity: EntityUuid,
    lease: GizmoLease,
    value: u16,
    last: Option<Cell>,
}

impl TileStroke {
    pub fn begin(
        documents: &mut DocumentWorkspace,
        document: DocumentId,
        mut brush: TileBrushState,
        count: Option<usize>,
    ) -> Result<Option<Self>, EditorError> {
        let Some((entity, _)) = selected_tilemap(documents.session(document)?) else {
            return Ok(None);
        };
        if count == Some(0) && !brush.erase {
            return Ok(None);
        }
        brush.clamp(count);
        let lease = documents.begin_gizmo_gesture(document, [entity])?;
        Ok(Some(Self {
            document,
            entity,
            lease,
            value: if brush.erase {
                0
            } else {
                brush.active_tile as u16 + 1
            },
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
        if self.last == cell {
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
        let mut edits = Vec::new();
        line(self.last.unwrap_or(end), end, |(x, y)| {
            let i = y as usize * map.width as usize + x as usize;
            let old = map.cells.0[i];
            if old != self.value {
                edits.push(i);
                map.cells.0[i] = self.value;
            }
        });
        if edits.is_empty() {
            self.last = Some(end);
            return Ok(false);
        }
        let component = ComponentTypeId::new(TilemapSource::COMPONENT_ID);
        let version = documents
            .session(self.document)?
            .registry()
            .editable(&component)?
            .version();
        if documents.paint_local_cells(
            self.document,
            &self.lease,
            entity,
            &map,
            self.value,
            &edits,
        )? {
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
                erase: false,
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
                erase: false,
            },
            Some(2),
        )
        .unwrap()
        .unwrap();
        assert!(!same.sample(&mut ws, Some((0, 0))).unwrap());
        assert!(!same.finish(&mut ws, true).unwrap());
        let erase = TileBrushState {
            erase: true,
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
                    erase: true,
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
