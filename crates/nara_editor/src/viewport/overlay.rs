use super::*;
use nara_editor_core::viewport::Gizmo2D;
use nara_editor_gizmo::OverlayFrame3d;
use nara_editor_viewport_wgpu::{OverlaySettings2d, OverlayTool2d};
use nara_editor_viewport_wgpu::{OverlaySettings3d, ViewportSnapshotRequest};

impl EditorViewport {
    pub(super) fn build_overlay(&self, session: &EditorSession) -> OverlayFrame {
        let tool = if self.brushing() {
            OverlayTool2d::TileBrush {
                hover: self.tile_brush_overlay(session),
            }
        } else {
            OverlayTool2d::Gizmo(self.tool)
        };
        self.scene.overlay_2d(
            self.camera_2d,
            session.selection().entities(),
            OverlaySettings2d {
                show_grid: self.show_grid,
                show_colliders: self.show_colliders,
                framing_guide: self.framing_guide_2d,
                tool,
            },
        )
    }

    pub(super) fn active_gizmo(&self, session: &EditorSession) -> Option<Gizmo2D> {
        self.scene.active_gizmo_2d(session.selection().entities())
    }

    pub(super) fn snapshot(
        &self,
        session: &EditorSession,
        layout: ViewportLayout,
    ) -> Option<ViewportSnapshot> {
        let active_handle = match self.drag.as_ref().map(|d| &d.action) {
            Some(DragAction::Spatial(drag)) => Some(drag.tool.preview()),
            _ => None,
        };
        Some(self.scene.snapshot(ViewportSnapshotRequest {
            document: session.preview_scene(),
            selection: session.selection(),
            stamp: self.last_revision?,
            camera: self.camera_3d,
            layout,
            mode: self.mode,
            tool: self.tool,
            space: self.space(),
            active_handle,
        }))
    }

    /// Recompute drag feedback from the last presented frame and current host layout.
    pub fn update_drop_preview(&mut self, tree: &UiTree, node: NodeId, layout: ViewportLayout) {
        let next = if self.mode != ViewportMode::ThreeD || self.view_mode_3d().is_game_camera() {
            None
        } else {
            tree.active_transfer_drags().find_map(|drag| {
                if drag.over()?.0 != node
                    || i64::from(drag.session().payload().kind().0)
                        != crate::panels::assets::ASSET_DRAG_KIND
                {
                    return None;
                }
                let frame = self.presented_snapshot.as_ref().filter(|s| {
                    s.mode == self.mode
                        && s.is_interactive_3d()
                        && s.layout == layout
                        && Some(s.stamp) == self.last_revision
                })?;
                let point = tree.pointer_position_in_for_device(
                    drag.surface(),
                    drag.key().device,
                    drag.key().pointer,
                )?;
                frame.placement(
                    layout.local(point),
                    self.gizmo_snap(tree.input_modifiers().shift).grid,
                )
            })
        };
        if self.drop_preview != next {
            self.drop_preview = next;
            self.dirty = true;
        }
    }

    pub(super) fn overlay_3d(&mut self, snapshot: &ViewportSnapshot) -> OverlayFrame3d {
        let (frame, visible_count) = self.scene.overlay_3d(
            snapshot,
            OverlaySettings3d {
                show_grid: self.show_grid,
                show_colliders: self.show_colliders,
                drop_preview: self.drop_preview,
                debug: &self.debug_overlays_3d,
            },
        );
        self.visible_spatial_count = visible_count;
        frame
    }
}
