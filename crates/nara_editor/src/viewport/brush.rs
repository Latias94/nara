use super::*;
use nara_editor_core::actions::TileBrushAction;

impl EditorViewport {
    pub fn brushing(&self) -> bool {
        self.mode == ViewportMode::TwoD && self.tool == ToolMode::TileBrush
    }
    pub(super) fn check_brush_mode(&mut self) {
        if self.mode == ViewportMode::ThreeD && self.tool == ToolMode::TileBrush {
            self.tool = ToolMode::Select;
        }
    }
    // Hover and HUD updates borrow the synchronized preview, avoiding a fresh
    // decode and allocation of the packed cell array on every pointer move.
    fn brush_map(
        &self,
        session: &EditorSession,
    ) -> Option<(EntityUuid, &nara_scene::components::TilemapSource)> {
        let [entity] = session.selection().entities() else {
            return None;
        };
        let map = self.scene.tile_source(*entity)?;
        map.validate().ok()?;
        Some((*entity, map))
    }
    pub(super) fn tile_count(&self, ws: &Workspace) -> Option<usize> {
        let (_, map) = self.brush_map(ws.session())?;
        Some(ws.preview_assets().tileset(map.tileset)?.tiles.len())
    }
    pub(crate) fn brush_command(&mut self, ws: &Workspace, action: TileBrushAction) -> bool {
        if !self.brushing() || self.dragging() {
            return false;
        }
        match action {
            TileBrushAction::Previous => {
                self.brush.active_tile = self.brush.active_tile.saturating_sub(1);
            }
            TileBrushAction::Next => {
                self.brush.active_tile = self.brush.active_tile.saturating_add(1);
            }
            TileBrushAction::Mode(mode) => self.brush.mode = mode,
        }
        self.brush.clamp(self.tile_count(ws));
        self.dirty = true;
        true
    }
    fn brush_grid(&self, session: &EditorSession) -> Option<TileGrid> {
        let (entity, map) = self.brush_map(session)?;
        TileGrid::new(map, self.scene.world_affine(entity)?)
    }
    pub(super) fn hover_cell(&self, grid: TileGrid) -> Option<(u32, u32)> {
        grid.cell(self.camera_2d.panel_to_world(self.brush_pointer?)?)
    }
    pub(crate) fn brush_label(&self) -> &'static str {
        match self.brush.mode {
            TileBrushMode::Paint => "Paint",
            TileBrushMode::Erase => "Erase",
            TileBrushMode::FloodFill => "Fill",
            TileBrushMode::Auto => "Auto",
        }
    }
    pub fn brush_hint(&self, session: &EditorSession) -> String {
        let Some((_, map)) = self.brush_map(session) else {
            return "Select a Tilemap entity to paint".into();
        };
        let mut text = format!("{} · {} × {}", self.brush_label(), map.width, map.height);
        if let Some((x, y)) = self
            .brush_grid(session)
            .and_then(|grid| self.hover_cell(grid))
        {
            text.push_str(&format!("   ({x}, {y})"));
        } else {
            text.push_str("   Shift+click to pick");
        }
        text
    }
    pub(super) fn tile_brush_overlay(&self, session: &EditorSession) -> Option<TileBrushOverlay> {
        let grid = self.brush_grid(session)?;
        let corners = grid.quad(self.hover_cell(grid)?)?;
        let erase = match self.drag.as_ref().map(|d| &d.action) {
            Some(DragAction::Tiles { stroke, .. }) => stroke.preview(),
            _ => self.brush.mode == TileBrushMode::Erase || self.quick_erase,
        };
        Some(TileBrushOverlay { corners, erase })
    }
    pub(super) fn start_brush(
        &mut self,
        ws: &mut Workspace,
        layout: ViewportLayout,
        shift: bool,
        button: PointerButton,
    ) -> Option<DragAction> {
        let grid = self.brush_grid(ws.session())?;
        let (x, y) = self.hover_cell(grid)?;
        if shift && button == PointerButton::Primary && !self.quick_erase {
            if let Some((_, map)) = self.brush_map(ws.session())
                && let Some(tile) =
                    map.cells.0[y as usize * map.width as usize + x as usize].checked_sub(1)
            {
                self.brush = TileBrushState {
                    active_tile: u32::from(tile),
                    mode: TileBrushMode::Paint,
                };
                self.brush.clamp(self.tile_count(ws));
            }
            return None;
        }
        let id = ws.active_tab().id;
        let erase = button == PointerButton::Secondary || self.quick_erase;
        let (_, map) = self.brush_map(ws.session())?;
        let started = match ws.preview_assets().tileset(map.tileset).cloned() {
            Some(tileset) => {
                TileStroke::begin_with_tileset(&mut ws.documents, id, self.brush, tileset, erase)
            }
            None if self.brush.mode == TileBrushMode::Auto => {
                ws.warn("Wait for the tileset to load before using Auto");
                return None;
            }
            None => TileStroke::begin_with_erase(&mut ws.documents, id, self.brush, None, erase),
        };
        let stroke = match started {
            Ok(stroke) => stroke?,
            Err(error) => {
                ws.warn(error.to_string());
                return None;
            }
        };
        Some(DragAction::Tiles {
            stroke: Box::new(stroke),
            grid,
            layout,
            camera: self.camera_2d,
        })
    }
}
