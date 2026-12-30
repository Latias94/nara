use super::*;
use fret_core::input::{CaptureRequest, CursorIcon, InputDeviceId, PointerCapture, PointerId};
use nara_editor_core::viewport::{GizmoDrag2D, GizmoSelection2D, GizmoTransformError};

pub(super) enum Start {
    Miss,
    Started(DragAction),
    Rejected,
}

pub(super) enum DragAction {
    Tiles {
        stroke: Box<TileStroke>,
        grid: TileGrid,
        layout: ViewportLayout,
        camera: ViewportCamera2D,
    },
    Marquee {
        frame: Rc<ViewportSnapshot>,
        start: PanelPoint,
    },
    Fly {
        last: Vec2,
        keys: [bool; 4],
    },
    Spatial(Box<SpatialDrag>),
    Pan {
        last: Vec2,
    },
    Orbit3D {
        last: Vec2,
    },
    Gizmo(TransformTool<GizmoDrag2D, GizmoSelection2D>),
}

pub(super) struct ActiveDrag {
    pub(super) device: InputDeviceId,
    pub(super) pointer: PointerId,
    pub(super) button: PointerButton,
    pub(super) action: DragAction,
}

impl ActiveDrag {
    pub(super) fn capture(
        mut self,
        tree: &mut UiTree,
        node: NodeId,
        viewport: &mut EditorViewport,
        ws: &mut Workspace,
    ) -> bool {
        let request = CaptureRequest::pointer(PointerCapture {
            id: self.pointer,
            button: self.button,
            target: node,
            pointer_lock: false,
            cancel_on_escape: true,
        })
        .with_device(self.device);
        if !tree.capture_pointer(request) {
            self.action.finish(ws, false);
            return false;
        }
        // Painting starts on press, even if the pointer never moves.
        if let DragAction::Tiles { stroke, grid, .. } = &mut self.action
            && let Err(error) =
                stroke.update_preview((&mut ws.documents).into(), viewport.hover_cell(*grid))
        {
            ws.warn(error.to_string());
            self.release(tree, node, ws, false);
            return false;
        }
        viewport.drag = Some(self);
        true
    }

    pub(super) fn release(
        self,
        tree: &mut UiTree,
        node: NodeId,
        ws: &mut Workspace,
        commit: bool,
    ) -> bool {
        let _ = tree.release_pointer_capture_for_device(self.device, self.pointer, node);
        self.action.finish(ws, commit)
    }
}

impl DragAction {
    /// Gestures projected against a fixed frame must also block camera zoom.
    pub(super) fn captured_layout(&self) -> Option<ViewportLayout> {
        match self {
            Self::Tiles { layout, .. } => Some(*layout),
            Self::Spatial(drag) => Some(drag.layout),
            Self::Marquee { frame, .. } => Some(frame.layout),
            _ => None,
        }
    }

    pub(super) fn cursor(&self) -> CursorIcon {
        match self {
            Self::Pan { .. } | Self::Fly { .. } | Self::Orbit3D { .. } => CursorIcon::Grabbing,
            Self::Gizmo(_) | Self::Spatial(_) => CursorIcon::Move,
            Self::Tiles { .. } | Self::Marquee { .. } => CursorIcon::Crosshair,
        }
    }

    // Move and release must sample through the same projection and snapping path.
    pub(super) fn sample(
        &mut self,
        ws: &mut Workspace,
        tree: &UiTree,
        node: NodeId,
        point: [f32; 2],
        snap: GizmoSnap,
    ) -> bool {
        let documents = (&mut ws.documents).into();
        let outcome = match self {
            Self::Tiles {
                stroke,
                grid,
                camera,
                layout,
            } => {
                let local = layout.local(point);
                let cell = camera
                    .panel_to_world(local)
                    .filter(|_| camera.contains(local))
                    .and_then(|world| grid.cell(world));
                stroke
                    .update_preview(documents, cell)
                    .map_err(GizmoTransformError::from)
            }
            Self::Spatial(drag) => drag
                .tool
                .update_preview(documents, (drag.layout.local(point), snap)),
            Self::Gizmo(tool) => {
                let Some(bounds) = tree.bounds(node) else {
                    return false;
                };
                let local = PanelPoint(Vec2::new(point[0] - bounds.x, point[1] - bounds.y));
                tool.update_preview(documents, (local, snap))
            }
            _ => return false,
        };
        match outcome {
            // A stroke can move its hover quad over an already painted cell.
            Ok(outcome) => {
                matches!(self, Self::Tiles { .. }) || outcome == ToolActionOutcome::PreviewChanged
            }
            Err(error) => {
                ws.warn(error.to_string());
                false
            }
        }
    }

    /// Ending a document gesture always invalidates the active handle or brush overlay.
    pub(super) fn finish(self, ws: &mut Workspace, commit: bool) -> bool {
        let documents = (&mut ws.documents).into();
        let result = match self {
            Self::Tiles { stroke, .. } => {
                EditorTool::finish(*stroke, documents, commit).map_err(GizmoTransformError::from)
            }
            Self::Gizmo(tool) => tool.finish(documents, commit),
            Self::Spatial(drag) => drag.tool.finish(documents, commit),
            _ => return false,
        };
        if let Err(error) = result {
            ws.warn(error.to_string());
        }
        true
    }
}

impl EditorViewport {
    pub fn cancel_if_resized(
        &mut self,
        tree: &mut UiTree,
        node: NodeId,
        scale: f32,
        ws: &mut Workspace,
    ) -> bool {
        let Some(layout) = self.drag.as_ref().and_then(|d| d.action.captured_layout()) else {
            return false;
        };
        if read_layout(tree, node, scale) == Some(layout) {
            return false;
        }
        if let Some(active) = self.drag.take() {
            active.release(tree, node, ws, false);
        }
        self.dirty = true;
        true
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn flying(&self) -> bool {
        matches!(self.drag.as_ref().map(|d| &d.action), Some(DragAction::Fly { keys, .. }) if keys.contains(&true))
    }

    pub fn tick_fly(&mut self, seconds: f32) {
        if let Some(DragAction::Fly {
            keys: [w, a, s, d], ..
        }) = self.drag.as_ref().map(|d| &d.action)
        {
            let velocity = Vec3::new(
                f32::from(*d) - f32::from(*a),
                0.,
                f32::from(*s) - f32::from(*w),
            );
            if velocity != Vec3::ZERO
                && self
                    .camera_3d
                    .fly_move(velocity.normalize() * 6., seconds.min(0.1))
                    .is_some()
            {
                self.dirty = true;
            }
        }
    }

    pub(super) fn begin_transform(
        &mut self,
        workspace: &mut Workspace,
        point: PanelPoint,
    ) -> Start {
        if self.presented_snapshot.as_ref().is_none_or(|frame| {
            frame.mode != self.mode
                || frame.stamp != workspace.preview_revision()
                || Some(frame.stamp) != self.last_revision
                || frame.selection != workspace.session().selection().entities()
                || frame.tool != self.tool
        }) {
            self.request_frames(1);
            return Start::Rejected;
        }
        if self.mode == ViewportMode::ThreeD {
            return self.spatial_start(workspace, point);
        }
        let Some(gizmo) = self.active_gizmo(workspace.session()) else {
            return Start::Miss;
        };
        let Some(drag) = gizmo.begin_drag(&self.camera_2d, self.tool, point) else {
            return Start::Miss;
        };
        let id = workspace.active_tab().id;
        match GizmoSelection2D::begin_in_workspace(&mut workspace.documents, id, gizmo, |p| {
            self.scene.world_3d(p)
        }) {
            Ok(Some(selection)) => Start::Started(DragAction::Gizmo(drag.bind(id, selection))),
            Ok(None) => Start::Miss,
            Err(error) => {
                workspace.warn(error.to_string());
                Start::Rejected
            }
        }
    }
}
