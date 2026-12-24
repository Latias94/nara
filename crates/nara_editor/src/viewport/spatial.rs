use super::*;
use nara_core::Ray3d;
use nara_editor_gizmo::{CharacterClearanceOverlay3d, ClearanceBlockKind3d, OverlayFrame3d};
use nara_editor_ipc::spatial_ai::{
    CapsuleClearanceReport3d, CapsuleProbe3d, ClearanceBlockKind, LocalRaycastHit3d,
    LocalSceneSpatialQuery,
};
use nara_editor_viewport::viewport3d::{GizmoDrag3d, GizmoSpace};
use nara_editor_viewport_wgpu::{OverlaySettings3d, ViewportSnapshotRequest};

/// Converts a pure-CPU [`CapsuleClearanceReport3d`] into a renderable 3D debug overlay probe.
#[must_use]
pub fn clearance_overlay_from_report(
    probe: CapsuleProbe3d,
    report: CapsuleClearanceReport3d,
) -> CharacterClearanceOverlay3d {
    CharacterClearanceOverlay3d {
        center: report.probe_center,
        half_height: probe.half_height,
        radius: probe.radius,
        clear: report.clear,
        clearance_deficit: report.clearance_deficit,
        contact_point: report.contact_point,
        contact_normal: report.contact_normal,
        block_kind: report.block_kind.map(|kind| match kind {
            ClearanceBlockKind::Radius => ClearanceBlockKind3d::Radius,
            ClearanceBlockKind::Headroom => ClearanceBlockKind3d::Headroom,
            ClearanceBlockKind::SolidOverlap => ClearanceBlockKind3d::SolidOverlap,
        }),
    }
}

pub fn read_layout(tree: &UiTree, node: NodeId, scale: f32) -> Option<ViewportLayout> {
    let bounds = tree.bounds(node)?;
    Some(ViewportLayout {
        origin: Vec2::new(bounds.x, bounds.y),
        size: PanelSize::new(bounds.width, bounds.height)?,
        scale,
    })
}

impl EditorViewport {
    pub(super) fn snapshot(
        &self,
        session: &EditorSession,
        layout: ViewportLayout,
    ) -> Option<ViewportSnapshot> {
        let active_handle = match self.drag.as_ref().map(|d| &d.action) {
            Some(DragAction::Spatial(drag)) => Some(drag.drag.handle()),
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

    /// Publish the interaction snapshot for a CPU-only host using its explicit camera.
    /// GPU hosts must wait for a successful texture submission and call presented().
    pub fn present_headless(
        &mut self,
        session: &EditorSession,
        layout: ViewportLayout,
    ) -> Option<&ViewportSnapshot> {
        if self.gpu.is_some() || self.last_revision?.document != session.stamp() {
            return None;
        }
        self.pending_frame = false;
        self.apply_layout(layout);
        self.pending_snapshot = Some(Rc::new(self.snapshot(session, layout)?));
        self.presented();
        self.presented_snapshot.as_deref()
    }

    /// Read the frame currently used for picking and placement.
    pub fn presented_snapshot(&self) -> Option<&ViewportSnapshot> {
        self.presented_snapshot.as_deref()
    }

    pub fn presented(&mut self) {
        if let Some(snapshot) = self.pending_snapshot.take() {
            self.presented_snapshot = Some(snapshot);
        }
    }

    pub fn can_cycle_shading_3d(&self) -> bool {
        self.mode == ViewportMode::ThreeD
            && !self.view_mode_3d().is_game_camera()
            && !self.dragging()
    }

    pub fn set_shading_3d(&mut self, shading: CameraShading3d) -> bool {
        if self.dragging() || self.shading_3d == shading {
            return false;
        }
        self.shading_3d = shading;
        self.dirty = true;
        true
    }

    pub fn cycle_shading_3d(&mut self) -> bool {
        use CameraShading3d::*;
        self.can_cycle_shading_3d()
            && self.set_shading_3d(match self.shading_3d {
                Lit => Unlit,
                Unlit => Wireframe,
                Wireframe => Normals,
                Normals => AmbientOcclusion,
                AmbientOcclusion => Lit,
            })
    }

    pub fn shading_label(&self) -> &'static str {
        use CameraShading3d::*;
        match self.shading_3d {
            Lit => "Lit",
            Unlit => "Unlit",
            Wireframe => "Wireframe",
            Normals => "Normals",
            AmbientOcclusion => "AO",
        }
    }

    pub fn toggle_projection(&mut self) -> bool {
        if self.mode != ViewportMode::ThreeD
            || self.view_mode_3d().is_game_camera()
            || self.drag.is_some()
        {
            return false;
        }
        let next = match self.camera_3d.projection() {
            ViewportProjection3D::Perspective { near, .. } => ViewportProjection3D::Orthographic {
                near,
                far: 100000.,
                vertical_size: 1.,
            },
            ViewportProjection3D::Orthographic { .. } => ViewportProjection3D::default(),
        };
        self.cancel_initial_frame();
        if self.camera_3d.set_projection(next).is_none() {
            return false;
        }
        self.dirty = true;
        true
    }

    pub fn snap_orientation_axis(&mut self, axis: usize) -> bool {
        self.set_orientation_axis(axis, true)
    }

    pub fn set_standard_view(&mut self, axis: usize) -> bool {
        self.set_orientation_axis(axis, false)
    }

    fn set_orientation_axis(&mut self, axis: usize, flip_if_aligned: bool) -> bool {
        if self.mode != ViewportMode::ThreeD
            || self.view_mode_3d().is_game_camera()
            || self.drag.is_some()
            || axis > 2
        {
            return false;
        }
        let focus = self.camera_3d.focus();
        let offset = self.camera_3d.position() - focus;
        let distance = offset.length();
        let current = offset.try_normalize().unwrap_or(Vec3::ZERO);
        let positive = match axis {
            0 => Vec3::X,
            1 => Vec3::Y,
            _ => Vec3::Z,
        };
        let direction = if flip_if_aligned && current.dot(positive) > 0.99 {
            -positive
        } else {
            positive
        };
        let Some(camera) = ViewportCamera3D::new(
            self.camera_3d.panel_size(),
            focus + direction * distance.max(0.01),
            focus,
            self.camera_3d.projection(),
        ) else {
            return false;
        };
        self.cancel_initial_frame();
        self.camera_3d = camera;
        self.dirty = true;
        true
    }

    pub fn toggle_space(&mut self) -> bool {
        if self.mode != ViewportMode::ThreeD
            || self.view_mode_3d().is_game_camera()
            || self.drag.is_some()
        {
            return false;
        }
        let space = self.space();
        self.manual_space = Some(match space {
            GizmoSpace::Local => GizmoSpace::World,
            GizmoSpace::World => GizmoSpace::Local,
        });
        self.dirty = true;
        true
    }
    pub(crate) fn space_label(&self) -> &'static str {
        match self.space() {
            GizmoSpace::World => "World",
            GizmoSpace::Local => "Local",
        }
    }

    pub(crate) fn projection_label(&self) -> &'static str {
        match self.camera_3d.projection() {
            ViewportProjection3D::Perspective { .. } => "Persp",
            ViewportProjection3D::Orthographic { .. } => "Ortho",
        }
    }

    fn space(&self) -> GizmoSpace {
        self.manual_space
            .unwrap_or(if self.tool == ToolMode::Scale {
                GizmoSpace::Local
            } else {
                GizmoSpace::World
            })
    }

    pub(super) fn spatial_start(&mut self, ws: &mut Workspace, point: PanelPoint) -> Start {
        if self.view_mode_3d().is_game_camera() {
            return Start::Rejected;
        }
        let Some(frame) = self.presented_snapshot.as_ref() else {
            self.request_frames(1);
            return Start::Rejected;
        };
        if frame.mode != self.mode
            || frame.view_mode_3d != self.view_mode_3d()
            || !frame.is_interactive_3d()
            || frame.stamp != ws.preview_revision()
            || Some(frame.stamp) != self.last_revision
            || frame.tool != self.tool
            || frame.selection != ws.session().selection().entities()
            || frame
                .gizmo
                .as_ref()
                .is_some_and(|(g, _)| g.space() != self.space())
        {
            self.request_frames(1);
            return Start::Rejected;
        }
        let Some((gizmo, geometry)) = &frame.gizmo else {
            return Start::Miss;
        };
        let Some(handle) = gizmo.hit_geometry(&frame.camera, point, geometry) else {
            return Start::Miss;
        };
        let Some(drag) = GizmoDrag3d::begin(*gizmo, &frame.camera, handle, point) else {
            return Start::Rejected;
        };
        let id = ws.active_tab().id;
        match GizmoSelection3d::begin_in_workspace(&mut ws.documents, id, *gizmo, |p| {
            self.scene.world_3d(p)
        }) {
            Ok(Some(selection)) => {
                self.camera_3d = frame.camera;
                Start::Started(DragAction::Spatial(Box::new(SpatialDrag {
                    drag,
                    selection,
                    layout: frame.layout,
                })))
            }
            Ok(None) => Start::Rejected,
            Err(error) => {
                ws.warn(error.to_string());
                Start::Rejected
            }
        }
    }

    pub fn has_drop_preview(&self) -> bool {
        self.drop_preview.is_some()
    }

    /// Recompute drag feedback from the last presented frame and current host layout.
    pub fn update_drop_preview(&mut self, tree: &UiTree, node: NodeId, layout: ViewportLayout) {
        let next = if self.mode != ViewportMode::ThreeD || self.view_mode_3d().is_game_camera() {
            None
        } else {
            tree.active_transfer_drags().find_map(|drag| {
                if drag.over?.0 != node
                    || i64::from(drag.session.payload().kind.0)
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
                    drag.surface,
                    drag.key.device,
                    drag.key.pointer,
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

    pub fn place_asset(
        &mut self,
        ws: &mut Workspace,
        path: nara_core::vfs::VfsPath,
        point: Option<PanelPoint>,
        snap: bool,
    ) -> bool {
        if self.drag.is_some() {
            return false;
        }
        let grid = self.gizmo_snap(snap).grid;
        if self.mode == ViewportMode::TwoD {
            let center = point
                .and_then(|p| self.camera_2d.panel_to_world(p))
                .unwrap_or(self.camera_2d.center());
            let center = grid
                .and_then(|grid| grid.snap_point_2d(center))
                .unwrap_or(center);
            return ws.create(center.0, Some(path), None).is_some();
        }
        if self.view_mode_3d().is_game_camera() {
            ws.warn("Switch to Studio 3D view to place assets in the 3D viewport.");
            return false;
        }
        let Some(frame) = self.presented_snapshot.as_ref().filter(|s| {
            s.stamp == ws.preview_revision()
                && s.mode == self.mode
                && s.is_interactive_3d()
                && Some(s.layout) == self.layout
        }) else {
            self.request_frames(1);
            return false;
        };
        let cursor = point.unwrap_or(PanelPoint(frame.camera.panel_size().as_vec2() * 0.5));
        let Some(preview) = frame.placement(cursor, grid) else {
            ws.warn("Point the camera at the ground to place a 3D asset.");
            return false;
        };
        match ws.place_3d(&path, preview) {
            Ok(()) => true,
            Err(error) => {
                ws.warn(error.to_string());
                false
            }
        }
    }

    pub fn toggle_mode(&mut self) {
        if self.drag.is_some() {
            return;
        }
        self.cancel_initial_frame();
        self.mode = match self.mode {
            ViewportMode::TwoD => ViewportMode::ThreeD,
            ViewportMode::ThreeD => ViewportMode::TwoD,
        };
        self.check_brush_mode();
        if self.mode == ViewportMode::TwoD
            && let Some(gpu) = &mut self.gpu
        {
            gpu.renderer.update_spatial_overlay(None);
        }
        self.manual_mode = true;
        self.dirty = true;
    }

    pub(super) fn frame_3d(&mut self, selection: &[EntityUuid]) {
        if let Some(bounds) = self.scene.bounds_3d(selection)
            && self.camera_3d.frame_bounds(bounds).is_some()
        {
            self.dirty = true;
        }
    }

    pub fn pick_3d(&self, point: PanelPoint) -> Option<EntityUuid> {
        if self.view_mode_3d().is_game_camera() {
            return None;
        }
        let frame = self
            .presented_snapshot
            .as_ref()
            .filter(|s| s.is_interactive_3d())?;
        frame
            .camera
            .pick(point, &frame.candidates)
            .map(|hit| hit.entity)
    }

    pub fn set_debug_overlays_3d(&mut self, overlays: DebugOverlays3d) {
        if self.debug_overlays_3d != overlays {
            self.debug_overlays_3d = overlays;
            self.dirty = true;
        }
    }

    /// Evaluates pure-CPU character capsule clearance against authored 3D scene colliders.
    #[must_use]
    pub fn probe_character_clearance_3d(
        &self,
        document: &SceneDocument,
        probe: CapsuleProbe3d,
    ) -> CapsuleClearanceReport3d {
        LocalSceneSpatialQuery::default().check_capsule_clearance(document, probe, None)
    }

    /// Sweeps a character capsule through authored 3D scene colliders to locate blocked doorways.
    #[must_use]
    pub fn probe_character_path_3d(
        &self,
        document: &SceneDocument,
        start_center: Vec3,
        end_center: Vec3,
        half_height: f32,
        radius: f32,
        steps: usize,
    ) -> CapsuleClearanceReport3d {
        LocalSceneSpatialQuery::default().probe_capsule_path(
            document,
            start_center,
            end_center,
            half_height,
            radius,
            steps,
            None,
        )
    }

    /// Casts a pure-CPU ray against authored 3D scene colliders.
    #[must_use]
    pub fn raycast_scene_3d(
        &self,
        document: &SceneDocument,
        ray: Ray3d,
        max_distance: f32,
    ) -> Option<LocalRaycastHit3d> {
        LocalSceneSpatialQuery::default().raycast(document, ray, max_distance, None)
    }

    pub fn gizmo_3d(
        &self,
        session: &EditorSession,
    ) -> Option<nara_editor_viewport::viewport3d::Gizmo3d> {
        self.scene.gizmo_3d(
            session.preview_scene(),
            session.selection().active(),
            self.tool,
            self.space(),
        )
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

pub(super) struct SpatialDrag {
    pub(super) layout: ViewportLayout,
    pub(super) drag: GizmoDrag3d,
    pub(super) selection: GizmoSelection3d,
}

impl SpatialDrag {
    pub(super) fn sample(
        &mut self,
        workspace: &mut Workspace,
        point: PanelPoint,
        snap: GizmoSnap,
    ) -> bool {
        let Some(delta) = self.drag.update(point, snap) else {
            return false;
        };
        let document = workspace.active_tab().id;
        match self
            .selection
            .apply_in_workspace(&mut workspace.documents, document, delta)
        {
            Ok(changed) => changed,
            Err(error) => {
                workspace.warn(error.to_string());
                false
            }
        }
    }
}
