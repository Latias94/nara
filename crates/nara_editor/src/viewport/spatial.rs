use super::*;
use nara_core::{Aabb3d, Mat4, Quat, Ray3d};
use nara_editor_core::spatial_ai::{
    CapsuleClearanceReport3d, CapsuleProbe3d, ClearanceBlockKind, LocalRaycastHit3d,
    LocalSceneSpatialQuery,
};
use nara_editor_core::viewport::Preview3dViewMode;
use nara_editor_core::viewport3d::{
    Gizmo3d, GizmoDrag3d, GizmoGeometry3d, GizmoMode3d, GizmoSpace, PickCandidate3D,
    PlacementPreview3D, PlacementSurface3D, pick_box_3d,
};
use nara_editor_gizmo::{
    CharacterClearanceOverlay3d, ClearanceBlockKind3d, DepthMode3d, DoorwayCalloutOverlay3d,
    GizmoVisual3d, JointOverlay3d, OverlayFrame3d, OverlayGrid3d, OverlayPrimitive3d,
    character_clearance_3d_primitives, collider_3d_primitives, doorway_callout_3d_primitives,
    gizmo_3d_primitives, joint_3d_primitives, light_3d_primitives, orientation_triad_layout,
};

/// Optional 3D debug overlays (joints, character capsule clearance probes, doorway callouts).
/// Empty by default so standard Studio captures are unaffected until explicitly populated.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DebugOverlays3d {
    pub joints: Vec<JointOverlay3d>,
    pub clearance_probes: Vec<CharacterClearanceOverlay3d>,
    pub doorway_callouts: Vec<DoorwayCalloutOverlay3d>,
}

impl DebugOverlays3d {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.joints.is_empty()
            && self.clearance_probes.is_empty()
            && self.doorway_callouts.is_empty()
    }

    pub fn clear(&mut self) {
        self.joints.clear();
        self.clearance_probes.clear();
        self.doorway_callouts.clear();
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Layout {
    pub origin: Vec2,
    pub size: PanelSize,
    pub scale: f32,
}
impl Layout {
    pub fn read(tree: &UiTree, node: NodeId, scale: f32) -> Option<Self> {
        let b = tree.bounds(node)?;
        Some(Self {
            origin: Vec2::new(b.x, b.y),
            size: PanelSize::new(b.width, b.height)?,
            scale,
        })
    }
    pub fn local(self, point: [f32; 2]) -> PanelPoint {
        PanelPoint(Vec2::from_array(point) - self.origin)
    }
}

/// Only promoted by the host after the scene surface actually reached the screen.
pub(super) struct Snapshot {
    pub stamp: PreviewStamp,
    pub camera: ViewportCamera3D,
    pub mode: ViewportMode,
    pub view_mode_3d: Preview3dViewMode,
    pub layout: Layout,
    pub selection: Vec<EntityUuid>,
    pub tool: ToolMode,
    pub candidates: Vec<PickCandidate3D>,
    pub gizmo: Option<(Gizmo3d, GizmoGeometry3d)>,
}

impl Snapshot {
    pub(super) const fn is_interactive_3d(&self) -> bool {
        matches!(self.mode, ViewportMode::ThreeD) && !self.view_mode_3d.is_game_camera()
    }

    pub(super) fn placement(
        &self,
        cursor: PanelPoint,
        grid: Option<GridSnap>,
    ) -> Option<PlacementPreview3D> {
        if !self.is_interactive_3d() {
            return None;
        }
        let surface = self
            .camera
            .pick(cursor, &self.candidates)
            .map(|hit| PlacementSurface3D {
                point: hit.position,
                normal: hit.normal,
            });
        PlacementPreview3D::project(self.camera, cursor, surface, grid)
    }

    pub fn select(&self, start: PanelPoint, end: PanelPoint, additive: bool) -> Vec<EntityUuid> {
        if !self.is_interactive_3d() {
            return self.selection.clone();
        }
        let hits = if start.0.distance_squared(end.0) < 9. {
            self.camera
                .pick(end, &self.candidates)
                .map(|hit| hit.entity)
                .into_iter()
                .collect()
        } else {
            pick_box_3d(self.camera, start, end, &self.candidates)
        };
        if !additive {
            return hits;
        }
        let mut selection = self.selection.clone();
        for hit in hits {
            if let Some(index) = selection.iter().position(|id| *id == hit) {
                selection.remove(index);
            } else {
                selection.push(hit);
            }
        }
        selection
    }
}

pub(super) fn orientation_axis_at(snapshot: &Snapshot, point: [f32; 2]) -> Option<usize> {
    if !snapshot.is_interactive_3d() {
        return None;
    }
    let local = snapshot.layout.local(point).0 * snapshot.layout.scale;
    let layout = orientation_triad_layout(
        snapshot.layout.size.as_vec2() * snapshot.layout.scale,
        snapshot.layout.scale,
        snapshot.camera.right(),
        snapshot.camera.up(),
    )?;
    layout.hit_test(local)
}

impl EditorViewport {
    pub(super) fn snapshot(&self, session: &EditorSession, layout: Layout) -> Option<Snapshot> {
        let spatial = self.mode == ViewportMode::ThreeD;
        let view_mode_3d = self.view_mode_3d();
        let interactive_spatial = spatial && !view_mode_3d.is_game_camera();
        let active = match self.drag.as_ref().map(|d| &d.action) {
            Some(DragAction::Spatial(drag)) => Some(drag.drag.handle()),
            _ => None,
        };
        let gizmo = interactive_spatial
            .then(|| self.gizmo_3d(session))
            .flatten()
            .and_then(|g| Some((g, g.geometry(&self.camera_3d, None, active)?)));
        let candidates = if interactive_spatial {
            self.scene
                .visible_3d()
                .filter(|(id, _, _)| session.selection().selectable(*id))
                .filter_map(|(id, marker, world)| self.scene.pick_candidate(id, marker, world))
                .collect()
        } else {
            Vec::new()
        };
        Some(Snapshot {
            stamp: self.last_revision?,
            camera: self.camera_3d,
            mode: self.mode,
            view_mode_3d,
            layout,
            selection: session.selection().entities().to_vec(),
            tool: self.tool,
            candidates,
            gizmo,
        })
    }

    #[cfg(test)]
    pub(crate) fn present_for_test(&mut self, ws: &Workspace, tree: &UiTree, node: NodeId) {
        self.sync_workspace(ws);
        let layout = Layout::read(tree, node, 1.0).expect("viewport bounds");
        self.pending_frame = false;
        self.apply_layout(layout);
        self.pending_snapshot = self.snapshot(ws.session(), layout).map(Rc::new);
        self.presented();
        assert!(self.presented_snapshot.is_some(), "presented test snapshot");
    }

    #[cfg(test)]
    pub(crate) fn update_drop_preview_for_test(&mut self, tree: &UiTree, node: NodeId) {
        if let Some(layout) = Layout::read(tree, node, 1.0) {
            self.update_drop_preview(tree, node, layout);
        }
    }

    #[cfg(test)]
    pub(crate) fn has_drop_preview(&self) -> bool {
        self.drop_preview.is_some()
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

    pub(super) fn update_drop_preview(&mut self, tree: &UiTree, node: NodeId, layout: Layout) {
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
            gpu.update_spatial_overlay(None);
        }
        self.manual_mode = true;
        self.dirty = true;
    }

    pub(super) fn frame_3d(&mut self, selection: &[EntityUuid]) {
        let points = self
            .scene
            .visible_3d()
            .filter(|(id, _, _)| selection.is_empty() || selection.contains(id))
            .filter_map(|(_, marker, world)| marker.bounds.transformed(world))
            .flat_map(|bounds| [bounds.min(), bounds.max()]);
        if let Some(bounds) = Aabb3d::from_points(points)
            && self.camera_3d.frame_bounds(bounds).is_some()
        {
            self.dirty = true;
        }
    }

    pub fn pick_3d(&self, point: PanelPoint) -> Option<EntityUuid> {
        if self.mode != ViewportMode::ThreeD || self.view_mode_3d().is_game_camera() {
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

    pub(super) fn gizmo_3d(&self, session: &EditorSession) -> Option<Gizmo3d> {
        let mode = match self.tool {
            ToolMode::Move => GizmoMode3d::Translate,
            ToolMode::Rotate => GizmoMode3d::Rotate,
            ToolMode::Scale => GizmoMode3d::Scale,
            _ => return None,
        };
        let active = session.selection().active()?;
        self.scene.marker(active)?;
        let world = self.scene.visible_pose(active)?;
        let space = self.space();
        let rotation = if space == GizmoSpace::Local {
            let rows = &session.preview_scene().entities;
            let row = &rows[rows.binary_search_by_key(&active, |row| row.id).ok()?];
            let local = row
                .typed::<nara_scene::spatial::Transform3d>()
                .ok()?
                .unwrap_or_default();
            let parent = match row.parent {
                Some(p) => self.scene.world_3d(p)?,
                None => nara_core::Affine3A::IDENTITY,
            };
            if mode == GizmoMode3d::Scale {
                return Gizmo3d::local_scale(world.translation.into(), parent, local.orientation());
            }
            nara_scene::spatial::Transform3d::try_from_affine(parent)?.orientation()
                * local.orientation()
        } else {
            Quat::IDENTITY
        };
        Gizmo3d::new(world.translation.into(), rotation, space, mode)
    }

    pub(super) fn overlay_3d(&mut self, snapshot: &Snapshot) -> OverlayFrame3d {
        let mut frame = OverlayFrame3d {
            grid: self.show_grid.then(OverlayGrid3d::default),
            ..Default::default()
        };
        self.visible_spatial_count = 0;
        for (id, marker, world) in self.scene.visible_3d() {
            self.visible_spatial_count += 1;
            let bounds = marker.bounds;
            let is_selected = self.scene.selected_3d(id);
            let selected_stroke = OverlayStroke::new(Color::rgb(1.0, 0.58, 0.12), 1.25);
            if marker.camera {
                let stroke = if is_selected {
                    selected_stroke
                } else {
                    OverlayStroke::new(Color::rgb(0.12, 0.79, 1.), 1.5)
                };
                camera_wireframe(&mut frame, Mat4::from(world), stroke);
            }
            if let Some(light) = marker.light(world, is_selected) {
                frame
                    .primitives
                    .extend(light_3d_primitives(light, DepthMode3d::DepthTested));
            }
            if self.show_colliders
                && let Some(collider) = marker.collider
            {
                let stroke = if is_selected {
                    selected_stroke
                } else {
                    OverlayStroke::new(Color::rgb(0.22, 0.84, 0.53), 1.75)
                };
                frame.primitives.extend(collider_3d_primitives(
                    world,
                    collider,
                    stroke,
                    DepthMode3d::DepthTested,
                ));
                continue;
            }
            if !is_selected || !marker.empty || marker.camera {
                continue;
            }
            frame.primitives.push(OverlayPrimitive3d::BoxWire {
                min: bounds.min(),
                max: bounds.max(),
                transform: Mat4::from(world),
                stroke: selected_stroke,
                depth: DepthMode3d::DepthTested,
            });
        }
        if let Some(preview) = self.drop_preview {
            let scale = snapshot
                .camera
                .world_units_per_pixel(preview.position())
                .unwrap_or(0.01);
            let stroke = OverlayStroke::new(Color::rgb(0.22, 0.84, 0.53), 2.);
            let depth = DepthMode3d::DepthTested;
            frame.primitives.push(OverlayPrimitive3d::BoxWire {
                min: Vec3::new(-16., 0., -16.) * scale,
                max: Vec3::new(16., 3., 16.) * scale,
                transform: Mat4::from_rotation_translation(
                    preview.transform().rotation,
                    preview.position(),
                ),
                stroke,
                depth,
            });
            frame.primitives.push(OverlayPrimitive3d::Line {
                from: preview.position(),
                to: preview.position() + preview.normal() * (32. * scale),
                stroke,
                depth,
            });
        }
        if !self.debug_overlays_3d.is_empty() {
            let debug_depth = DepthMode3d::DepthDimmed {
                occluded_alpha_scale: 0.35,
            };
            for &joint in &self.debug_overlays_3d.joints {
                frame
                    .primitives
                    .extend(joint_3d_primitives(joint, debug_depth));
            }
            for &probe in &self.debug_overlays_3d.clearance_probes {
                frame
                    .primitives
                    .extend(character_clearance_3d_primitives(probe, debug_depth));
            }
            for &doorway in &self.debug_overlays_3d.doorway_callouts {
                frame
                    .primitives
                    .extend(doorway_callout_3d_primitives(doorway, debug_depth));
            }
        }
        if let Some((_, geometry)) = &snapshot.gizmo {
            frame.primitives.extend(gizmo_3d_primitives(
                geometry
                    .handles
                    .iter()
                    .copied()
                    .map(GizmoVisual3d::axis_colored),
                0.30,
            ));
        }
        frame.primitives.push(OverlayPrimitive3d::Orientation {
            right: snapshot.camera.right(),
            up: snapshot.camera.up(),
            forward: snapshot.camera.forward(),
            scale: snapshot.layout.scale,
        });
        frame
    }
}

pub(super) fn camera_wireframe(frame: &mut OverlayFrame3d, transform: Mat4, stroke: OverlayStroke) {
    let depth = DepthMode3d::DepthTested;
    frame.primitives.push(OverlayPrimitive3d::BoxWire {
        min: Vec3::new(-0.21, -0.14, 0.),
        max: Vec3::new(0.21, 0.14, 0.24),
        transform,
        stroke,
        depth,
    });
    let mut edge = |from, to| {
        frame.primitives.push(OverlayPrimitive3d::Line {
            from: transform.transform_point3(from),
            to: transform.transform_point3(to),
            stroke,
            depth,
        })
    };
    let corners = [
        Vec3::new(-0.47, -0.29, -0.74),
        Vec3::new(0.47, -0.29, -0.74),
        Vec3::new(0.47, 0.29, -0.74),
        Vec3::new(-0.47, 0.29, -0.74),
    ];
    for (index, corner) in corners.into_iter().enumerate() {
        edge(Vec3::ZERO, corner);
        edge(corner, corners[(index + 1) % 4]);
    }
    let left = Vec3::new(-0.14, 0.33, -0.74);
    let right = Vec3::new(0.14, 0.33, -0.74);
    let tip = Vec3::new(0., 0.48, -0.74);
    edge(left, right);
    edge(right, tip);
    edge(tip, left);
}

pub(super) struct SpatialDrag {
    pub(super) layout: Layout,
    pub(super) drag: nara_editor_core::viewport3d::GizmoDrag3d,
    pub(super) selection: nara_editor_core::viewport3d::GizmoSelection3d,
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
