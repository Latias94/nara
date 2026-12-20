use super::*;
use nara_editor_core::actions::TileBrushAction;

impl DragAction {
    pub(super) fn sample_tiles(&mut self, ws: &mut Workspace, point: [f32; 2]) {
        let Self::Tiles {
            stroke,
            grid,
            layout,
            camera,
        } = self
        else {
            return;
        };
        let local = layout.local(point);
        let cell = camera
            .panel_to_world(local)
            .filter(|_| camera.contains(local))
            .and_then(|world| grid.cell(world));
        if let Err(error) = stroke.sample(&mut ws.documents, cell) {
            ws.warn(error.to_string());
        }
    }
}

impl EditorViewport {
    pub(crate) fn brushing(&self) -> bool {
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
        Some(ws.preview_assets().tilesets.get(&map.tileset)?.tiles.len())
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
    fn hover_cell(&self, grid: TileGrid) -> Option<(u32, u32)> {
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
    pub(crate) fn brush_hint(&self, session: &EditorSession) -> String {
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
    pub(super) fn brush_overlay(&self, session: &EditorSession, frame: &mut OverlayFrame) {
        let Some(grid) = self.brush_grid(session) else {
            return;
        };
        let Some(corners) = self.hover_cell(grid).and_then(|cell| grid.quad(cell)) else {
            return;
        };
        let erase = match self.drag.as_ref().map(|d| &d.action) {
            Some(DragAction::Tiles { stroke, .. }) => stroke.erasing(),
            _ => self.brush.mode == TileBrushMode::Erase || self.quick_erase,
        };
        let color = if erase {
            Color::rgba(1., 0.1, 0.08, 1.)
        } else {
            Color::rgba(0.12, 1., 0.72, 1.)
        };
        frame.primitives.push(OverlayPrimitive::Rect {
            corners,
            stroke: OverlayStroke::new(Color::rgba(0., 0., 0., 0.7), 4.),
        });
        frame.primitives.push(OverlayPrimitive::Rect {
            corners,
            stroke: OverlayStroke::new(color, 2.),
        });
        if erase {
            for i in 0..2 {
                frame.primitives.push(OverlayPrimitive::Line {
                    from: corners[i],
                    to: corners[i + 2],
                    stroke: OverlayStroke::new(color, 1.5),
                });
            }
        }
    }
    pub(super) fn start_brush(
        &mut self,
        ws: &mut Workspace,
        layout: Layout,
        shift: bool,
        input: ActiveDragInput,
        tree: &mut UiTree,
        node: NodeId,
    ) {
        let ActiveDragInput {
            device,
            pointer,
            button,
        } = input;
        let Some(grid) = self.brush_grid(ws.session()) else {
            return;
        };
        let Some((x, y)) = self.hover_cell(grid) else {
            return;
        };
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
            return;
        }
        let id = ws.active_tab().id;
        let erase = button == PointerButton::Secondary || self.quick_erase;
        let started = if self.brush.mode == TileBrushMode::Auto {
            let Some((_, map)) = self.brush_map(ws.session()) else {
                return;
            };
            let Some(tileset) = ws.preview_assets().tilesets.get(&map.tileset).cloned() else {
                ws.warn("Wait for the tileset to load before using Auto");
                return;
            };
            TileStroke::begin_auto(&mut ws.documents, id, self.brush, tileset, erase)
        } else if let Some(tileset) = self
            .brush_map(ws.session())
            .and_then(|(_, map)| ws.preview_assets().tilesets.get(&map.tileset).cloned())
        {
            TileStroke::begin_with_tileset(&mut ws.documents, id, self.brush, tileset, erase)
        } else {
            let count = self.tile_count(ws);
            TileStroke::begin_with_erase(&mut ws.documents, id, self.brush, count, erase)
        };
        let mut stroke = match started {
            Ok(Some(stroke)) => stroke,
            Ok(None) => return,
            Err(error) => {
                ws.warn(error.to_string());
                return;
            }
        };
        if !tree.capture_pointer(
            CaptureRequest::pointer(PointerCapture {
                id: pointer,
                button,
                target: node,
                pointer_lock: false,
                cancel_on_escape: true,
            })
            .with_device(device),
        ) {
            let _ = stroke.finish(&mut ws.documents, false);
            return;
        }
        if let Err(error) = stroke.sample(&mut ws.documents, Some((x, y))) {
            ws.warn(error.to_string());
            let _ = stroke.finish(&mut ws.documents, false);
            let _ = tree.release_pointer_capture_for_device(device, pointer, node);
            return;
        }
        self.drag = Some(ActiveDrag {
            device,
            pointer,
            button,
            action: DragAction::Tiles {
                stroke: Box::new(stroke),
                grid,
                layout,
                camera: self.camera_2d,
            },
        });
    }
}
