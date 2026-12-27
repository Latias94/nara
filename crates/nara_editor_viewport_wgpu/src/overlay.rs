use nara_core::{Aabb3d, Color, EntityUuid, Mat4, Quat, Vec2, Vec3};
use nara_editor_core::{SelectionState, ToolMode};
use nara_editor_core::{
    viewport::{
        CameraFramingGuide2d, Gizmo2D, GizmoGeometry2D, GridSnap, PanelPoint, PanelSize,
        Preview3dViewMode, ViewportCamera2D, WorldPoint,
    },
    viewport3d::{
        Gizmo3d, GizmoGeometry3d, GizmoHandle3d, GizmoMode3d, GizmoSpace, PickCandidate3D,
        PlacementPreview3D, PlacementSurface3D, ViewportCamera3D, pick_box_3d,
    },
};
use nara_editor_gizmo::{
    CharacterClearanceOverlay3d, DepthMode3d, DoorwayCalloutOverlay3d, GizmoVisual3d,
    JointOverlay3d, OverlayFrame, OverlayFrame3d, OverlayGrid, OverlayGrid3d, OverlayPrimitive,
    OverlayPrimitive3d, OverlayStroke, character_clearance_3d_primitives, collider_3d_primitives,
    doorway_callout_3d_primitives, gizmo_3d_primitives, joint_3d_primitives, light_3d_primitives,
    orientation_triad_layout,
};
use nara_scene::authoring::SceneDocument;

use crate::{PreviewScene, PreviewStamp};
mod ai;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewportMode {
    TwoD,
    ThreeD,
}

impl ViewportMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::TwoD => "2D",
            Self::ThreeD => "3D",
        }
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportLayout {
    pub origin: Vec2,
    pub size: PanelSize,
    pub scale: f32,
}
impl ViewportLayout {
    pub fn local(self, point: [f32; 2]) -> PanelPoint {
        PanelPoint(Vec2::from_array(point) - self.origin)
    }
}

/// Picking and gizmo geometry for one frame, which a host can retain through presentation.
pub struct ViewportSnapshot {
    pub stamp: PreviewStamp,
    pub camera: ViewportCamera3D,
    pub mode: ViewportMode,
    pub view_mode_3d: Preview3dViewMode,
    pub layout: ViewportLayout,
    pub selection: Vec<EntityUuid>,
    pub tool: ToolMode,
    pub candidates: Vec<PickCandidate3D>,
    pub gizmo: Option<(Gizmo3d, GizmoGeometry3d)>,
}

impl ViewportSnapshot {
    pub const fn is_interactive_3d(&self) -> bool {
        matches!(self.mode, ViewportMode::ThreeD) && !self.view_mode_3d.is_game_camera()
    }

    pub fn placement(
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

    pub fn orientation_axis_at(&self, point: [f32; 2]) -> Option<usize> {
        if !self.is_interactive_3d() {
            return None;
        }
        let local = self.layout.local(point).0 * self.layout.scale;
        let layout = orientation_triad_layout(
            self.layout.size.as_vec2() * self.layout.scale,
            self.layout.scale,
            self.camera.right(),
            self.camera.up(),
        )?;
        layout.hit_test(local)
    }
}

/// Authoring data and controls from which to build the interaction snapshot.
pub struct ViewportSnapshotRequest<'a> {
    pub document: &'a SceneDocument,
    pub selection: &'a SelectionState,
    pub stamp: PreviewStamp,
    pub camera: ViewportCamera3D,
    pub layout: ViewportLayout,
    pub mode: ViewportMode,
    pub tool: ToolMode,
    pub space: GizmoSpace,
    pub active_handle: Option<GizmoHandle3d>,
}

pub struct OverlaySettings2d {
    pub show_grid: bool,
    pub show_colliders: bool,
    pub framing_guide: CameraFramingGuide2d,
    pub tool: OverlayTool2d,
}

pub enum OverlayTool2d {
    Gizmo(ToolMode),
    TileBrush { hover: Option<TileBrushOverlay> },
}

pub struct TileBrushOverlay {
    pub corners: [Vec2; 4],
    pub erase: bool,
}

pub struct OverlaySettings3d<'a> {
    pub show_grid: bool,
    pub show_colliders: bool,
    pub drop_preview: Option<PlacementPreview3D>,
    pub debug: &'a DebugOverlays3d,
}

impl PreviewScene {
    pub fn snapshot(&self, request: ViewportSnapshotRequest<'_>) -> ViewportSnapshot {
        let view_mode_3d = self.view_mode_3d();
        let interactive = request.mode == ViewportMode::ThreeD && !view_mode_3d.is_game_camera();
        let gizmo = interactive
            .then(|| {
                self.gizmo_3d(
                    request.document,
                    request.selection.active(),
                    request.tool,
                    request.space,
                )
            })
            .flatten()
            .and_then(|g| Some((g, g.geometry(&request.camera, None, request.active_handle)?)));
        let candidates = if interactive {
            self.visible_3d()
                .filter(|(id, _, _)| request.selection.selectable(*id))
                .flat_map(|(id, marker, world)| {
                    self.pick_candidates(id, marker, world, request.camera)
                })
                .collect()
        } else {
            Vec::new()
        };
        ViewportSnapshot {
            stamp: request.stamp,
            camera: request.camera,
            mode: request.mode,
            view_mode_3d,
            layout: request.layout,
            selection: request.selection.entities().to_vec(),
            tool: request.tool,
            candidates,
            gizmo,
        }
    }

    pub fn bounds_3d(&self, selection: &[EntityUuid]) -> Option<Aabb3d> {
        let points = self
            .visible_3d()
            .filter(|(id, _, _)| selection.is_empty() || selection.contains(id))
            .filter_map(|(_, marker, world)| marker.bounds.transformed(world))
            .flat_map(|bounds| [bounds.min(), bounds.max()]);
        Aabb3d::from_points(points)
    }

    pub fn visible_3d_count(&self) -> usize {
        self.visible_3d().count()
    }

    pub fn overlay_2d(
        &self,
        camera: ViewportCamera2D,
        selection: &[EntityUuid],
        settings: OverlaySettings2d,
    ) -> OverlayFrame {
        let mut frame = OverlayFrame {
            view: None,
            grid: settings.show_grid.then(OverlayGrid::default),
            primitives: Vec::new(),
        };
        ai::append_2d(self.ai, &self.ai_overlay, &mut frame);
        if settings.show_colliders {
            self.append_colliders(
                &mut frame,
                OverlayStroke::new(Color::rgba(0.28, 0.85, 0.56, 0.72), 1.5),
            );
        }
        if let Some(corners) = settings.framing_guide.world_corners() {
            frame.primitives.push(OverlayPrimitive::Rect {
                corners,
                stroke: OverlayStroke::new(Color::rgba(1.0, 0.78, 0.24, 0.90), 1.5),
            });
            if let Some(safe) = settings.framing_guide.safe_corners() {
                frame.primitives.push(OverlayPrimitive::Rect {
                    corners: safe,
                    stroke: OverlayStroke::new(Color::rgba(1.0, 0.78, 0.24, 0.45), 1.0),
                });
            }
        }
        let selection_stroke = OverlayStroke::new(Color::rgba(0.32, 0.74, 1.0, 0.95), 2.0);
        for &entity in selection {
            self.append_light_occluder(entity, &mut frame);
            if let Some(quad) = self.selection_quad(entity) {
                let corners = quad.world_corners().map(|pt| pt.0);
                frame.primitives.push(OverlayPrimitive::Rect {
                    corners,
                    stroke: selection_stroke,
                });
            }
        }
        match settings.tool {
            OverlayTool2d::Gizmo(tool) => {
                if let Some(gizmo) = self.active_gizmo_2d(selection) {
                    append_gizmo_2d(&mut frame, gizmo, camera, tool);
                }
            }
            OverlayTool2d::TileBrush { hover: Some(hover) } => append_tile_brush(&mut frame, hover),
            OverlayTool2d::TileBrush { hover: None } => {}
        }
        frame
    }

    pub fn active_gizmo_2d(&self, selection: &[EntityUuid]) -> Option<Gizmo2D> {
        let active = *selection.last()?;
        let affine = self.world_affine(active)?;
        let angle = affine.matrix2.x_axis.y.atan2(affine.matrix2.x_axis.x);
        Gizmo2D::new(WorldPoint(affine.translation), angle)
    }

    pub fn gizmo_3d(
        &self,
        document: &SceneDocument,
        active: Option<EntityUuid>,
        tool: ToolMode,
        space: GizmoSpace,
    ) -> Option<Gizmo3d> {
        let mode = match tool {
            ToolMode::Move => GizmoMode3d::Translate,
            ToolMode::Rotate => GizmoMode3d::Rotate,
            ToolMode::Scale => GizmoMode3d::Scale,
            _ => return None,
        };
        let active = active?;
        self.marker(active)?;
        let world = self.visible_pose(active)?;
        let rotation = if space == GizmoSpace::Local {
            let rows = &document.entities;
            let row = &rows[rows.binary_search_by_key(&active, |row| row.id).ok()?];
            let local = row
                .typed::<nara_scene::spatial::Transform>()
                .ok()?
                .unwrap_or_default();
            let parent = match row.parent {
                Some(p) => self.world_3d(p)?,
                None => nara_core::Affine3A::IDENTITY,
            };
            if mode == GizmoMode3d::Scale {
                return Gizmo3d::local_scale(world.translation.into(), parent, local.orientation());
            }
            nara_scene::spatial::Transform::try_from_affine(parent)?.orientation()
                * local.orientation()
        } else {
            Quat::IDENTITY
        };
        Gizmo3d::new(world.translation.into(), rotation, space, mode)
    }

    pub fn overlay_3d(
        &self,
        snapshot: &ViewportSnapshot,
        settings: OverlaySettings3d<'_>,
    ) -> (OverlayFrame3d, usize) {
        let mut frame = OverlayFrame3d {
            grid: settings.show_grid.then(OverlayGrid3d::default),
            ..Default::default()
        };
        let mut visible_count = 0;
        for (id, marker, world) in self.visible_3d() {
            visible_count += 1;
            let bounds = marker.bounds;
            let is_selected = self.selected_3d(id);
            let selected_stroke = OverlayStroke::new(Color::rgb(1.0, 0.58, 0.12), 1.25);
            if marker.sprite
                && is_selected
                && let Some(quad) = self.sprite_quad(id, world, snapshot.camera)
            {
                let (c, r, u) = (quad.center, quad.right_half, quad.up_half);
                let corners = [c - r - u, c + r - u, c + r + u, c - r + u];
                for i in 0..4 {
                    frame.primitives.push(OverlayPrimitive3d::Line {
                        from: corners[i],
                        to: corners[(i + 1) % 4],
                        stroke: selected_stroke,
                        depth: DepthMode3d::DepthTested,
                    });
                }
            }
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
            if settings.show_colliders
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
        if let Some(preview) = settings.drop_preview {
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
        ai::append_3d(self.ai, &self.ai_overlay, &mut frame);
        if !settings.debug.is_empty() {
            let debug_depth = DepthMode3d::DepthDimmed {
                occluded_alpha_scale: 0.35,
            };
            for &joint in &settings.debug.joints {
                frame
                    .primitives
                    .extend(joint_3d_primitives(joint, debug_depth));
            }
            for &probe in &settings.debug.clearance_probes {
                frame
                    .primitives
                    .extend(character_clearance_3d_primitives(probe, debug_depth));
            }
            for &doorway in &settings.debug.doorway_callouts {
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
        (frame, visible_count)
    }
}

fn append_gizmo_2d(
    frame: &mut OverlayFrame,
    gizmo: Gizmo2D,
    camera: ViewportCamera2D,
    tool: ToolMode,
) {
    let x_stroke = OverlayStroke::new(Color::rgba(0.95, 0.36, 0.36, 0.95), 2.5);
    let y_stroke = OverlayStroke::new(Color::rgba(0.36, 0.88, 0.44, 0.95), 2.5);
    let ring_stroke = OverlayStroke::new(Color::rgba(0.45, 0.72, 1.0, 0.90), 2.0);
    match gizmo.geometry(&camera, tool) {
        Some(GizmoGeometry2D::Move(axes) | GizmoGeometry2D::Scale(axes)) => {
            frame.primitives.push(OverlayPrimitive::Line {
                from: axes.pivot.0,
                to: axes.x_end.0,
                stroke: x_stroke,
            });
            frame.primitives.push(OverlayPrimitive::Line {
                from: axes.pivot.0,
                to: axes.y_end.0,
                stroke: y_stroke,
            });
            frame.primitives.push(OverlayPrimitive::Circle {
                center: axes.pivot.0,
                radius: axes.center_radius,
                stroke: ring_stroke,
            });
        }
        Some(GizmoGeometry2D::Rotate(ring)) => {
            frame.primitives.push(OverlayPrimitive::Circle {
                center: ring.pivot.0,
                radius: ring.radius,
                stroke: ring_stroke,
            });
        }
        None => {
            frame.primitives.push(OverlayPrimitive::Circle {
                center: gizmo.pivot().0,
                radius: 8.0 / camera.zoom().max(0.01),
                stroke: ring_stroke,
            });
        }
    }
}

fn append_tile_brush(
    frame: &mut OverlayFrame,
    TileBrushOverlay { corners, erase }: TileBrushOverlay,
) {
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

fn camera_wireframe(frame: &mut OverlayFrame3d, transform: Mat4, stroke: OverlayStroke) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_wireframe_has_body_frustum_and_up_triangle() {
        let mut frame = OverlayFrame3d::default();
        camera_wireframe(
            &mut frame,
            nara_core::Mat4::IDENTITY,
            OverlayStroke::new(Color::rgb(1., 0.6, 0.), 1.),
        );
        assert!(matches!(
            frame.primitives[0],
            OverlayPrimitive3d::BoxWire { .. }
        ));
        assert_eq!(
            frame
                .primitives
                .iter()
                .filter(|primitive| matches!(primitive, OverlayPrimitive3d::Line { .. }))
                .count(),
            11
        );
    }
}
