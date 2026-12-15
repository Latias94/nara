use super::*;
use nara_core::{Aabb3d, Mat4, Quat};
use nara_editor_core::viewport3d::{
    AngleSnap, Gizmo3d, GizmoMode3d, GizmoSpace, PickCandidate3D, ScaleSnap, pick_ray_3d,
};
use nara_editor_gizmo::{
    DepthMode3d, GizmoVisual3d, OverlayFrame3d, OverlayGrid3d, OverlayPrimitive3d,
    collider_3d_primitives, gizmo_3d_primitives, light_3d_primitives,
};

impl EditorViewport {
    pub fn toggle_mode(&mut self) {
        if self.drag.is_some() {
            return;
        }
        self.mode = match self.mode {
            ViewportMode::TwoD => ViewportMode::ThreeD,
            ViewportMode::ThreeD => ViewportMode::TwoD,
        };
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
        if !self.camera_3d.contains(point) {
            return None;
        }
        let ray = self.camera_3d.panel_to_ray(point)?;
        let candidates: Vec<_> = self
            .scene
            .visible_3d()
            .filter_map(|(id, marker, world)| PickCandidate3D::new(id, marker.bounds, world))
            .collect();
        let hit = pick_ray_3d(ray, &candidates)?;
        self.camera_3d
            .world_to_panel(hit.position)
            .map(|_| hit.entity)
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
        // World-axis scaling of a rotated entity would introduce shear, which authored
        // TRS cannot represent. Align scale handles with the selected local axes.
        let (rotation, space) = if mode == GizmoMode3d::Scale {
            let rotation = nara_scene::spatial::Transform3d::try_from_affine(world)
                .map_or(Quat::IDENTITY, |pose| pose.orientation());
            (rotation, GizmoSpace::Local)
        } else {
            (Quat::IDENTITY, GizmoSpace::World)
        };
        Gizmo3d::new(world.translation.into(), rotation, space, mode)
    }

    pub(super) fn overlay_3d(&mut self, session: &EditorSession) -> OverlayFrame3d {
        let mut frame = OverlayFrame3d {
            grid: self.show_grid.then(OverlayGrid3d::default),
            ..Default::default()
        };
        let selected: std::collections::HashSet<_> =
            session.selection().entities().iter().copied().collect();
        self.visible_spatial_count = 0;
        for (id, marker, world) in self.scene.visible_3d() {
            self.visible_spatial_count += 1;
            let bounds = marker.bounds;
            let is_selected = selected.contains(&id);
            let stroke = if is_selected {
                OverlayStroke::new(Color::rgb(1.0, 0.65, 0.12), 2.5)
            } else {
                OverlayStroke::new(Color::rgb(0.37, 0.66, 0.89), 1.5)
            };
            if let Some(light) = marker.light(world, is_selected) {
                frame
                    .primitives
                    .extend(light_3d_primitives(light, DepthMode3d::DepthTested));
                if !is_selected {
                    continue;
                }
            }
            if self.show_colliders
                && let Some(collider) = marker.collider
            {
                let stroke = if is_selected {
                    stroke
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
            frame.primitives.push(OverlayPrimitive3d::BoxWire {
                min: bounds.min(),
                max: bounds.max(),
                transform: Mat4::from(world),
                stroke,
                depth: DepthMode3d::DepthTested,
            });
        }
        let active = match self.drag.as_ref().map(|d| &d.action) {
            Some(DragAction::Spatial(drag)) => Some(drag.drag.handle()),
            _ => None,
        };
        if let Some(geometry) = self
            .gizmo_3d(session)
            .and_then(|g| g.geometry(&self.camera_3d, None, active))
        {
            frame.primitives.extend(gizmo_3d_primitives(
                geometry
                    .handles
                    .into_iter()
                    .map(GizmoVisual3d::axis_colored),
                0.25,
            ));
        }
        frame
    }
}

pub(super) struct SpatialDrag {
    pub(super) drag: nara_editor_core::viewport3d::GizmoDrag3d,
    pub(super) selection: nara_editor_core::viewport3d::GizmoSelection3d,
}

impl SpatialDrag {
    pub(super) fn sample(
        &mut self,
        workspace: &mut Workspace,
        point: PanelPoint,
        snapping: bool,
    ) -> bool {
        let snap = if snapping {
            GizmoSnap {
                grid: GridSnap::new(1.0),
                angle: AngleSnap::from_degrees(15.0),
                scale: ScaleSnap::new(0.1),
            }
        } else {
            GizmoSnap::default()
        };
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
