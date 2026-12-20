//! Build world-space debug overlays from scene data.

use std::{
    collections::BTreeMap,
    f32::consts::{FRAC_PI_2, PI, TAU},
};

use nara_core::{Affine3A, Color, Mat4, Vec3};

use crate::OverlayStroke;

use super::{DepthMode3d, OverlayPrimitive3d};

const AXES: [Vec3; 3] = [Vec3::X, Vec3::Y, Vec3::Z];
const RADIAL_AXES: [Vec3; 4] = [Vec3::X, Vec3::Z, Vec3::NEG_X, Vec3::NEG_Z];
const RING_SEGMENTS: usize = 64;
const CAP_SEGMENTS: usize = RING_SEGMENTS / 2;

/// Collider geometry in the local coordinate system of its pose.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ColliderOverlay3d {
    Box {
        half_extents: Vec3,
    },
    Sphere {
        radius: f32,
    },
    /// Half the distance between the hemisphere centers along local Y.
    Capsule {
        half_height: f32,
        radius: f32,
    },
    Cylinder {
        half_height: f32,
        radius: f32,
    },
    /// The base is at `-half_height` and the apex is at `half_height` on local Y.
    Cone {
        half_height: f32,
        radius: f32,
    },
    Segment {
        start: Vec3,
        end: Vec3,
    },
}

/// Outlines a collider at its world pose. Affine transforms that stretch or shear a ring
/// produce line segments along the transformed circle.
#[must_use]
pub fn collider_3d_primitives(
    transform: Affine3A,
    shape: ColliderOverlay3d,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    if !transform.is_finite()
        || transform.matrix3.as_dmat3().determinant() == 0.0
        || !valid_stroke(stroke)
    {
        return Vec::new();
    }

    let depth = finite_depth(depth);
    let mut primitives = Vec::new();
    let local_line = |output: &mut Vec<_>, from, to| {
        push_line(
            output,
            transform.transform_point3(from),
            transform.transform_point3(to),
            stroke,
            depth,
        );
    };
    let local_ring = |output: &mut Vec<_>, center, plane, radius| {
        collider_ring(output, transform, center, plane, radius, stroke, depth);
    };
    match shape {
        ColliderOverlay3d::Box { half_extents }
            if half_extents.is_finite() && half_extents.min_element() > 0.0 =>
        {
            primitives.extend(box_wire(
                -half_extents,
                half_extents,
                transform.into(),
                stroke,
                depth,
            ));
        }
        ColliderOverlay3d::Sphere { radius }
        | ColliderOverlay3d::Capsule {
            half_height: 0.0,
            radius,
        } if positive_finite(radius) => {
            for plane in [[Vec3::X, Vec3::Y], [Vec3::Z, Vec3::X], [Vec3::Y, Vec3::Z]] {
                local_ring(&mut primitives, Vec3::ZERO, plane, radius);
            }
        }
        ColliderOverlay3d::Capsule {
            half_height,
            radius,
        }
        | ColliderOverlay3d::Cylinder {
            half_height,
            radius,
        }
        | ColliderOverlay3d::Cone {
            half_height,
            radius,
        } if positive_finite(half_height) && positive_finite(radius) => {
            let bottom = Vec3::NEG_Y * half_height;
            let top = Vec3::Y * half_height;
            let plane = [Vec3::Z, Vec3::X];
            let cone = matches!(shape, ColliderOverlay3d::Cone { .. });
            local_ring(&mut primitives, bottom, plane, radius);
            if !cone {
                local_ring(&mut primitives, top, plane, radius);
            }
            for axis in RADIAL_AXES {
                let side = axis * radius;
                let (from, to) = if cone {
                    (top, bottom + side)
                } else {
                    (bottom + side, top + side)
                };
                local_line(&mut primitives, from, to);
            }
            if matches!(shape, ColliderOverlay3d::Capsule { .. }) {
                for axis in [Vec3::X, Vec3::Z] {
                    for (center, outward) in [(bottom, Vec3::NEG_Y), (top, Vec3::Y)] {
                        let side = axis * radius;
                        let mut from = center + side;
                        for step in 1..CAP_SEGMENTS {
                            let (sin, cos) = (PI * step as f32 / CAP_SEGMENTS as f32).sin_cos();
                            let to = center + side * cos + outward * (radius * sin);
                            local_line(&mut primitives, from, to);
                            from = to;
                        }
                        local_line(&mut primitives, from, center - side);
                    }
                }
            }
        }
        ColliderOverlay3d::Segment { start, end } => local_line(&mut primitives, start, end),
        _ => {}
    }
    primitives
}

fn collider_ring(
    output: &mut Vec<OverlayPrimitive3d>,
    transform: Affine3A,
    center: Vec3,
    plane: [Vec3; 2],
    radius: f32,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) {
    let center = transform.transform_point3(center);
    let [u, v] = plane.map(|axis| transform.transform_vector3(axis * radius));
    if !center.is_finite() || !u.is_finite() || !v.is_finite() {
        return;
    }
    let [du, dv] = [u.as_dvec3(), v.as_dvec3()];
    let [lu, lv] = [du.length(), dv.length()];
    let Some(normal) = du.cross(dv).try_normalize() else {
        return;
    };
    if (lu - lv).abs() <= 1.0e-5 * lu.max(lv) && du.dot(dv).abs() <= 1.0e-5 * lu * lv {
        push_ring(output, center, normal.as_vec3(), lu as f32, stroke, depth);
        return;
    }

    let first = center + u;
    let mut from = first;
    for step in 1..RING_SEGMENTS {
        let (sin, cos) = (TAU * step as f32 / RING_SEGMENTS as f32).sin_cos();
        let to = center + u * cos + v * sin;
        push_line(output, from, to, stroke, depth);
        from = to;
    }
    push_line(output, from, first, stroke, depth);
}

/// One bone given by its endpoints in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoneOverlay3d {
    pub parent: Vec3,
    pub child: Vec3,
    pub selected: bool,
}

/// Outlines bones as octahedrons. A short bone draws as a joint cross at its parent.
#[must_use]
pub fn skeleton_3d_primitives(
    bones: &[BoneOverlay3d],
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    let depth = finite_depth(depth);
    let mut primitives = Vec::new();
    for draw_selected in [false, true] {
        for &BoneOverlay3d {
            parent,
            child,
            selected,
        } in bones
        {
            if selected != draw_selected || !parent.is_finite() || !child.is_finite() {
                continue;
            }
            let stroke = if selected {
                OverlayStroke::new(Color::rgb(1.0, 0.65, 0.15), 3.0)
            } else {
                OverlayStroke::new(Color::rgb(0.24, 0.55, 1.0), 2.0)
            };
            let offset = child.as_dvec3() - parent.as_dvec3();
            let length = offset.length();
            if length <= 1.0e-5 {
                push_cross(&mut primitives, parent, 0.025, stroke, depth);
                continue;
            }

            let direction = (offset / length).as_vec3();
            let (u, v) = direction.any_orthonormal_pair();
            let center = (parent.as_dvec3() + offset * 0.2).as_vec3();
            let radius = (length * 0.1) as f32;
            let collar = [u, v, -u, -v].map(|axis| center + axis * radius);
            for (i, corner) in collar.into_iter().enumerate() {
                push_line(&mut primitives, parent, corner, stroke, depth);
                push_line(&mut primitives, corner, child, stroke, depth);
                push_line(
                    &mut primitives,
                    corner,
                    collar[(i + 1) % collar.len()],
                    stroke,
                    depth,
                );
            }
        }
    }
    primitives
}

/// A borrowed navigation surface with indexed polygon boundaries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NavMeshOverlay3d<'a> {
    pub vertices: &'a [Vec3],
    pub polygons: &'a [&'a [u32]],
}

impl NavMeshOverlay3d<'_> {
    /// Fills each polygon with a fan from its first corner and draws the original polygon edges.
    /// Use convex polygons or order the corners so the first corner can see the entire polygon.
    /// Only polygons with valid vertices and nonzero area contribute fill and edges.
    #[must_use]
    pub fn primitives(
        self,
        fill: Color,
        interior_edge: OverlayStroke,
        boundary_edge: OverlayStroke,
        y_offset: f32,
        depth: DepthMode3d,
    ) -> Vec<OverlayPrimitive3d> {
        if !y_offset.is_finite() {
            return Vec::new();
        }
        let depth = finite_depth(depth);
        let offset = Vec3::Y * y_offset;
        let show_fill = valid_color(fill);
        let mut primitives = Vec::new();
        let mut edges = BTreeMap::new();
        let mut corners = Vec::new();

        'polygons: for (polygon_id, &polygon) in self.polygons.iter().enumerate() {
            if polygon.len() < 3 {
                continue;
            }
            corners.clear();
            for &index in polygon {
                let Some(point) = self
                    .vertices
                    .get(index as usize)
                    .map(|&point| point + offset)
                else {
                    continue 'polygons;
                };
                if !point.is_finite() {
                    continue 'polygons;
                }
                corners.push(point);
            }

            let a = corners[0];
            let origin = a.as_dvec3();
            let mut has_area = false;
            for (&b, &c) in corners[1..].iter().zip(&corners[2..]) {
                let cross = (b.as_dvec3() - origin).cross(c.as_dvec3() - origin);
                if cross.length_squared() > 0.0 {
                    has_area = true;
                    if show_fill {
                        primitives.push(OverlayPrimitive3d::Triangle {
                            corners: [a, b, c],
                            color: fill,
                            depth,
                        });
                    }
                }
            }
            if !has_area {
                continue;
            }

            for (i, &a) in polygon.iter().enumerate() {
                let j = (i + 1) % polygon.len();
                let b = polygon[j];
                if corners[i] == corners[j] {
                    continue;
                }
                // A repeated edge within one polygon still has only one owner.
                let (count, last_polygon) = edges
                    .entry((a.min(b), a.max(b)))
                    .or_insert((1_usize, polygon_id));
                if *last_polygon != polygon_id {
                    *count += 1;
                    *last_polygon = polygon_id;
                }
            }
        }

        for (is_boundary, stroke) in [(false, interior_edge), (true, boundary_edge)] {
            if !valid_stroke(stroke) {
                continue;
            }
            for (&(a, b), &(count, _)) in &edges {
                if (count == 1) == is_boundary {
                    push_line(
                        &mut primitives,
                        self.vertices[a as usize] + offset,
                        self.vertices[b as usize] + offset,
                        stroke,
                        depth,
                    );
                }
            }
        }
        primitives
    }
}

/// Builds navigation surface fills and outlines with a world-space Y offset above the scene.
/// See [`NavMeshOverlay3d::primitives`] for the polygon winding and validity requirements.
#[must_use]
pub fn navmesh_3d_primitives(
    vertices: &[Vec3],
    polygons: &[&[u32]],
    fill: Color,
    interior_edge: OverlayStroke,
    boundary_edge: OverlayStroke,
    y_offset: f32,
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    NavMeshOverlay3d { vertices, polygons }.primitives(
        fill,
        interior_edge,
        boundary_edge,
        y_offset,
        depth,
    )
}

/// World-space geometry of a light. Spot angles are half-angles in radians and their range
/// is measured from the emitter to the falloff boundary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LightOverlay3d {
    Directional {
        position: Vec3,
        direction: Vec3,
        color: Color,
        length: f32,
    },
    Point {
        position: Vec3,
        range: f32,
        color: Color,
    },
    Spot {
        position: Vec3,
        direction: Vec3,
        range: f32,
        inner_angle: f32,
        outer_angle: f32,
        color: Color,
    },
}

/// Builds light direction and range guides using the light's linear color.
#[must_use]
pub fn light_3d_primitives(light: LightOverlay3d, depth: DepthMode3d) -> Vec<OverlayPrimitive3d> {
    let (position, color) = match light {
        LightOverlay3d::Directional {
            position, color, ..
        }
        | LightOverlay3d::Point {
            position, color, ..
        }
        | LightOverlay3d::Spot {
            position, color, ..
        } => (position, color),
    };
    if !position.is_finite() || !valid_color(color) {
        return Vec::new();
    }
    let depth = finite_depth(depth);
    let stroke = OverlayStroke::new(color, 1.5);
    let mut primitives = Vec::new();
    match light {
        LightOverlay3d::Directional {
            direction, length, ..
        } if positive_finite(length) => {
            let Some(direction) = normalized(direction) else {
                return primitives;
            };
            let radius = length * 0.2;
            let head_radius = length * 0.05;
            push_ring(&mut primitives, position, direction, radius, stroke, depth);
            let (u, v) = direction.any_orthonormal_pair();
            for axis in [u, v, -u, -v] {
                let origin = position + axis * radius;
                let bounds = origin.abs() + (direction * length).abs() + Vec3::splat(head_radius);
                if head_radius > 0.0 && bounds.is_finite() {
                    primitives.push(OverlayPrimitive3d::Arrow {
                        origin,
                        direction,
                        length,
                        head_length: length * 0.2,
                        head_radius,
                        shaft_width_px: stroke.width_px,
                        color,
                        depth,
                    });
                }
            }
        }
        LightOverlay3d::Point { range, .. } if positive_finite(range) => {
            for normal in AXES {
                push_ring(&mut primitives, position, normal, range, stroke, depth);
            }
            push_cross(&mut primitives, position, range * 0.1, stroke, depth);
        }
        LightOverlay3d::Spot {
            direction,
            range,
            inner_angle,
            outer_angle,
            ..
        } if positive_finite(range) && positive_finite(outer_angle) && outer_angle <= FRAC_PI_2 => {
            let Some(direction) = normalized(direction) else {
                return primitives;
            };
            // The renderer attenuates by radial distance to the light.
            let cone_rim = |angle: f32| {
                let (sin, cos) = angle.sin_cos();
                (position + direction * (range * cos.max(0.0)), range * sin)
            };
            let (center, radius) = cone_rim(outer_angle);
            push_ring(&mut primitives, center, direction, radius, stroke, depth);
            let (u, v) = direction.any_orthonormal_pair();
            for axis in [u, v, -u, -v] {
                push_line(
                    &mut primitives,
                    position,
                    center + axis * radius,
                    stroke,
                    depth,
                );
            }
            if inner_angle > 0.0 && inner_angle < outer_angle {
                let (center, radius) = cone_rim(inner_angle);
                let dimmed = Color {
                    a: color.a.min(1.0) * 0.5,
                    ..color
                };
                push_ring(
                    &mut primitives,
                    center,
                    direction,
                    radius,
                    OverlayStroke::new(dimmed, stroke.width_px),
                    depth,
                );
            }
        }
        _ => {}
    }
    primitives
}

/// Outlines a camera's reverse-Z clip box. When the far plane maps to infinity or has a
/// near-zero homogeneous W relative to the near plane, the visible guide ends at NDC `z = 0.001`.
#[must_use]
pub fn camera_frustum_3d_primitives(
    clip_to_world: Mat4,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    if !clip_to_world.is_finite()
        || clip_to_world.as_dmat4().determinant() == 0.0
        || !valid_stroke(stroke)
    {
        return Vec::new();
    }

    let far_w = clip_to_world.w_axis.w;
    let near_w = f64::from(far_w) + f64::from(clip_to_world.z_axis.w);
    let far_z = if f64::from(far_w).abs() <= near_w.abs() * 1.0e-12 {
        0.001
    } else {
        0.0
    };
    let transform = if near_w < 0.0 {
        -clip_to_world
    } else {
        clip_to_world
    };
    box_wire(
        Vec3::new(-1.0, -1.0, far_z),
        Vec3::ONE,
        transform,
        stroke,
        finite_depth(depth),
    )
    .into_iter()
    .collect()
}

/// World-space authored 3D joint anchor link, primary axis, and optional angular limit arc.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JointOverlay3d {
    pub anchor_a: Vec3,
    pub anchor_b: Vec3,
    /// Primary hinge or slider axis in world space.
    pub axis: Vec3,
    /// Optional angular limits `(min_rad, max_rad)` drawn around `axis` at `anchor_a`.
    pub angular_limits: Option<(f32, f32)>,
    /// Visual scale of axis and anchor markers in world units.
    pub scale: f32,
    pub selected: bool,
}

/// Builds 3D debug primitives for an authored joint: anchor markers, anchor link segment,
/// primary axis arrow, and optional angular limit fan.
#[must_use]
pub fn joint_3d_primitives(joint: JointOverlay3d, depth: DepthMode3d) -> Vec<OverlayPrimitive3d> {
    if !joint.anchor_a.is_finite()
        || !joint.anchor_b.is_finite()
        || !joint.axis.is_finite()
        || !positive_finite(joint.scale)
    {
        return Vec::new();
    }
    let Some(axis) = normalized(joint.axis) else {
        return Vec::new();
    };
    let depth = finite_depth(depth);
    let anchor_color = if joint.selected {
        Color::rgb(1.0, 0.72, 0.16)
    } else {
        Color::rgb(0.24, 0.78, 0.96)
    };
    let axis_color = if joint.selected {
        Color::rgb(1.0, 0.45, 0.12)
    } else {
        Color::rgb(0.96, 0.84, 0.24)
    };
    let anchor_stroke = OverlayStroke::new(anchor_color, if joint.selected { 2.5 } else { 1.75 });
    let link_stroke = OverlayStroke::new(Color::rgba(0.72, 0.86, 1.0, 0.85), 1.5);
    let axis_stroke = OverlayStroke::new(axis_color, if joint.selected { 2.5 } else { 2.0 });

    let mut primitives = Vec::new();
    let cross_half = joint.scale * 0.22;
    push_cross(
        &mut primitives,
        joint.anchor_a,
        cross_half,
        anchor_stroke,
        depth,
    );
    if joint.anchor_a != joint.anchor_b {
        push_cross(
            &mut primitives,
            joint.anchor_b,
            cross_half,
            anchor_stroke,
            depth,
        );
        push_line(
            &mut primitives,
            joint.anchor_a,
            joint.anchor_b,
            link_stroke,
            depth,
        );
    }

    let axis_start = joint.anchor_a - axis * (joint.scale * 0.5);
    let axis_length = joint.scale * 1.25;
    let head_length = joint.scale * 0.24;
    let head_radius = joint.scale * 0.08;
    let bounds = axis_start.abs() + (axis * axis_length).abs() + Vec3::splat(head_radius);
    if bounds.is_finite() {
        primitives.push(OverlayPrimitive3d::Arrow {
            origin: axis_start,
            direction: axis,
            length: axis_length,
            head_length,
            head_radius,
            shaft_width_px: axis_stroke.width_px,
            color: axis_color,
            depth,
        });
    }

    if let Some((min_angle, max_angle)) = joint.angular_limits
        && min_angle.is_finite()
        && max_angle.is_finite()
        && min_angle <= max_angle
    {
        let span = (max_angle - min_angle).min(TAU);
        let radius = joint.scale * 0.55;
        let (u, v) = axis.any_orthonormal_pair();
        let limit_stroke = OverlayStroke::new(Color::rgba(0.98, 0.56, 0.18, 0.90), 1.5);
        let point_at = |angle: f32| {
            let (sin, cos) = angle.sin_cos();
            joint.anchor_a + (u * cos + v * sin) * radius
        };
        let start_pt = point_at(min_angle);
        let end_pt = point_at(min_angle + span);
        push_line(
            &mut primitives,
            joint.anchor_a,
            start_pt,
            limit_stroke,
            depth,
        );
        push_line(&mut primitives, joint.anchor_a, end_pt, limit_stroke, depth);
        let segments = ((span / TAU) * RING_SEGMENTS as f32)
            .ceil()
            .clamp(4.0, RING_SEGMENTS as f32) as usize;
        let mut prev = start_pt;
        for step in 1..=segments {
            let angle = min_angle + span * (step as f32 / segments as f32);
            let next = point_at(angle);
            push_line(&mut primitives, prev, next, limit_stroke, depth);
            prev = next;
        }
    }

    primitives
}

/// Reason a character capsule clearance probe failed at a doorway or obstacle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearanceBlockKind3d {
    /// Horizontal width/radius is narrower than the character capsule radius.
    Radius,
    /// Overhead ceiling/lintel clearance is shorter than the character capsule height.
    Headroom,
    /// Solid overlap or combined vertical and horizontal obstruction.
    SolidOverlap,
}

/// World-space character controller capsule clearance probe diagnostic.
/// Draws green when `clear` is true and red when blocked, including contact normal and deficit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterClearanceOverlay3d {
    /// Center of the upright Y-aligned capsule in world space.
    pub center: Vec3,
    /// Half-height of the cylindrical middle segment (total height = `2 * (half_height + radius)`).
    pub half_height: f32,
    /// Capsule radius in world units.
    pub radius: f32,
    /// True when the capsule fits cleanly without obstruction.
    pub clear: bool,
    /// Positive clearance deficit in world units when blocked (`0.0` when clear).
    pub clearance_deficit: f32,
    /// Optional contact/obstruction point on the blocking geometry.
    pub contact_point: Option<Vec3>,
    /// Optional outward contact normal pointing away from the blocking surface.
    pub contact_normal: Option<Vec3>,
    /// Optional diagnostic classification of the obstruction.
    pub block_kind: Option<ClearanceBlockKind3d>,
}

/// Builds 3D debug primitives for a character capsule clearance probe (green = clear, red = blocked)
/// plus ground footprint, headroom ring, contact marker, normal arrow, and clearance deficit bar.
#[must_use]
pub fn character_clearance_3d_primitives(
    probe: CharacterClearanceOverlay3d,
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    if !probe.center.is_finite()
        || !probe.half_height.is_finite()
        || probe.half_height < 0.0
        || !positive_finite(probe.radius)
        || !probe.clearance_deficit.is_finite()
    {
        return Vec::new();
    }
    let depth = finite_depth(depth);
    let primary_color = if probe.clear {
        Color::rgb(0.18, 0.88, 0.42)
    } else {
        Color::rgb(0.96, 0.22, 0.22)
    };
    let primary_stroke = OverlayStroke::new(primary_color, 2.0);
    let mut primitives = collider_3d_primitives(
        Affine3A::from_translation(probe.center),
        ColliderOverlay3d::Capsule {
            half_height: probe.half_height,
            radius: probe.radius,
        },
        primary_stroke,
        depth,
    );

    let total_half_height = probe.half_height + probe.radius;
    let foot_center = probe.center - Vec3::Y * total_half_height;
    let head_center = probe.center + Vec3::Y * total_half_height;
    let guide_stroke = OverlayStroke::new(
        Color::rgba(primary_color.r, primary_color.g, primary_color.b, 0.65),
        1.25,
    );
    push_ring(
        &mut primitives,
        foot_center,
        Vec3::Y,
        probe.radius,
        guide_stroke,
        depth,
    );
    push_ring(
        &mut primitives,
        head_center,
        Vec3::Y,
        probe.radius * 0.85,
        guide_stroke,
        depth,
    );

    if !probe.clear {
        let marker = probe
            .contact_point
            .filter(|point| point.is_finite())
            .unwrap_or(probe.center);
        let contact_color = match probe.block_kind {
            Some(ClearanceBlockKind3d::Headroom) => Color::rgb(1.0, 0.62, 0.12),
            Some(ClearanceBlockKind3d::Radius | ClearanceBlockKind3d::SolidOverlap) | None => {
                Color::rgb(1.0, 0.28, 0.20)
            }
        };
        let contact_stroke = OverlayStroke::new(contact_color, 2.5);
        push_cross(
            &mut primitives,
            marker,
            (probe.radius * 0.35).max(0.06),
            contact_stroke,
            depth,
        );
        if let Some(normal) = probe.contact_normal.and_then(normalized) {
            let deficit = probe.clearance_deficit.max(0.0);
            let arrow_len = deficit.max(probe.radius * 0.75).max(0.2);
            let head_len = (arrow_len * 0.28).min(0.18);
            let head_rad = (head_len * 0.42).max(0.02);
            let bounds = marker.abs() + (normal * arrow_len).abs() + Vec3::splat(head_rad);
            if bounds.is_finite() {
                primitives.push(OverlayPrimitive3d::Arrow {
                    origin: marker,
                    direction: normal,
                    length: arrow_len,
                    head_length: head_len,
                    head_radius: head_rad,
                    shaft_width_px: 2.5,
                    color: contact_color,
                    depth,
                });
            }
            if deficit > 1.0e-4 {
                let deficit_stroke = OverlayStroke::new(Color::rgb(1.0, 0.90, 0.18), 3.0);
                push_line(
                    &mut primitives,
                    marker,
                    marker + normal * deficit,
                    deficit_stroke,
                    depth,
                );
            }
        }
    }

    primitives
}

/// World-space doorway callout overlay highlighting walkable vs blocked opening dimensions
/// against a required character capsule width and height.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DoorwayCalloutOverlay3d {
    /// Center of the doorway threshold on the floor.
    pub center: Vec3,
    /// Horizontal axis spanning left-to-right across the doorway jambs.
    pub width_axis: Vec3,
    /// Measured clear horizontal opening width between jambs.
    pub opening_width: f32,
    /// Measured clear vertical opening height from floor to lintel.
    pub opening_height: f32,
    /// Required character capsule width (`2 * radius`).
    pub required_width: f32,
    /// Required character capsule total height (`2 * (half_height + radius)`).
    pub required_height: f32,
    /// True when both width and height satisfy the character capsule.
    pub walkable: bool,
}

/// Builds 3D debug wireframe callouts for a doorway portal: green when walkable, red with
/// explicit width/headroom deficit guides when blocked.
#[must_use]
pub fn doorway_callout_3d_primitives(
    callout: DoorwayCalloutOverlay3d,
    depth: DepthMode3d,
) -> Vec<OverlayPrimitive3d> {
    if !callout.center.is_finite()
        || !callout.width_axis.is_finite()
        || !positive_finite(callout.opening_width)
        || !positive_finite(callout.opening_height)
        || !positive_finite(callout.required_width)
        || !positive_finite(callout.required_height)
    {
        return Vec::new();
    }
    let Some(width_axis) = normalized(callout.width_axis) else {
        return Vec::new();
    };
    let depth = finite_depth(depth);
    let portal_color = if callout.walkable {
        Color::rgb(0.18, 0.88, 0.42)
    } else {
        Color::rgb(0.96, 0.22, 0.22)
    };
    let portal_stroke = OverlayStroke::new(portal_color, 2.25);

    let half_w = callout.opening_width * 0.5;
    let bl = callout.center - width_axis * half_w;
    let br = callout.center + width_axis * half_w;
    let tl = bl + Vec3::Y * callout.opening_height;
    let tr = br + Vec3::Y * callout.opening_height;

    let mut primitives = Vec::new();
    push_line(&mut primitives, bl, br, portal_stroke, depth);
    push_line(&mut primitives, bl, tl, portal_stroke, depth);
    push_line(&mut primitives, br, tr, portal_stroke, depth);
    push_line(&mut primitives, tl, tr, portal_stroke, depth);

    if !callout.walkable {
        let warn_stroke = OverlayStroke::new(Color::rgb(1.0, 0.72, 0.14), 2.0);
        // Cross out the blocked portal opening.
        push_line(&mut primitives, bl, tr, warn_stroke, depth);
        push_line(&mut primitives, br, tl, warn_stroke, depth);

        // Highlight required width frame when narrower than the character capsule diameter.
        if callout.opening_width < callout.required_width {
            let req_half = callout.required_width * 0.5;
            let mid_y = Vec3::Y * (callout.opening_height * 0.5);
            let req_l = callout.center - width_axis * req_half + mid_y;
            let req_r = callout.center + width_axis * req_half + mid_y;
            let deficit_stroke = OverlayStroke::new(Color::rgb(1.0, 0.26, 0.22), 2.75);
            push_line(&mut primitives, req_l, req_r, deficit_stroke, depth);
        }

        // Highlight required headroom bar when shorter than the character capsule height.
        if callout.opening_height < callout.required_height {
            let lintel_mid = callout.center + Vec3::Y * callout.opening_height;
            let req_top = callout.center + Vec3::Y * callout.required_height;
            let deficit_stroke = OverlayStroke::new(Color::rgb(1.0, 0.60, 0.12), 2.75);
            push_line(&mut primitives, lintel_mid, req_top, deficit_stroke, depth);
            push_line(
                &mut primitives,
                req_top - width_axis * half_w,
                req_top + width_axis * half_w,
                deficit_stroke,
                depth,
            );
        }
    }

    primitives
}

fn box_wire(
    min: Vec3,
    max: Vec3,
    transform: Mat4,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) -> Option<OverlayPrimitive3d> {
    for x in [min.x, max.x] {
        for y in [min.y, max.y] {
            for z in [min.z, max.z] {
                let point = transform * Vec3::new(x, y, z).extend(1.0);
                if !point.is_finite() || point.w <= 0.0 || !(point.truncate() / point.w).is_finite()
                {
                    return None;
                }
            }
        }
    }
    Some(OverlayPrimitive3d::BoxWire {
        min,
        max,
        transform,
        stroke,
        depth,
    })
}

fn push_line(
    output: &mut Vec<OverlayPrimitive3d>,
    from: Vec3,
    to: Vec3,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) {
    if from.is_finite() && to.is_finite() && from != to {
        output.push(OverlayPrimitive3d::Line {
            from,
            to,
            stroke,
            depth,
        });
    }
}

fn push_ring(
    output: &mut Vec<OverlayPrimitive3d>,
    center: Vec3,
    normal: Vec3,
    radius: f32,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) {
    if positive_finite(radius) && (center.abs() + Vec3::splat(radius)).is_finite() {
        output.push(OverlayPrimitive3d::Ring {
            center,
            normal,
            radius,
            stroke,
            depth,
        });
    }
}

fn push_cross(
    output: &mut Vec<OverlayPrimitive3d>,
    center: Vec3,
    half_extent: f32,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) {
    for axis in AXES {
        let offset = axis * half_extent;
        push_line(output, center - offset, center + offset, stroke, depth);
    }
}

fn positive_finite(value: f32) -> bool {
    value > 0.0 && value.is_finite()
}

fn normalized(vector: Vec3) -> Option<Vec3> {
    Some(vector.as_dvec3().try_normalize()?.as_vec3())
}

fn valid_color(Color { r, g, b, a }: Color) -> bool {
    a > 0.0 && [r, g, b, a].into_iter().all(f32::is_finite)
}

fn valid_stroke(stroke: OverlayStroke) -> bool {
    positive_finite(stroke.width_px) && valid_color(stroke.color)
}

fn finite_depth(depth: DepthMode3d) -> DepthMode3d {
    match depth {
        DepthMode3d::DepthDimmed {
            occluded_alpha_scale,
        } if !occluded_alpha_scale.is_finite() => DepthMode3d::DepthTested,
        _ => depth,
    }
}

#[cfg(test)]
mod tests {
    use nara_core::{Mat3, Quat, Vec4, camera::rh::proj::directx};

    use super::*;

    const STROKE: OverlayStroke = OverlayStroke::new(Color::WHITE, 2.0);
    const DEPTH: DepthMode3d = DepthMode3d::DepthDimmed {
        occluded_alpha_scale: 0.3,
    };

    #[test]
    fn box_and_segment_keep_the_affine_pose() {
        let pose = Affine3A::from_scale_rotation_translation(
            Vec3::new(2.0, -3.0, 4.0),
            Quat::from_rotation_z(FRAC_PI_2),
            Vec3::new(4.0, -2.0, 1.0),
        );
        let half_extents = Vec3::new(0.5, 1.0, 2.0);
        assert_eq!(
            collider_3d_primitives(pose, ColliderOverlay3d::Box { half_extents }, STROKE, DEPTH),
            [OverlayPrimitive3d::BoxWire {
                min: -half_extents,
                max: half_extents,
                transform: pose.into(),
                stroke: STROKE,
                depth: DEPTH,
            }]
        );
        let (start, end) = (Vec3::X, Vec3::Y);
        assert_eq!(
            collider_3d_primitives(
                pose,
                ColliderOverlay3d::Segment { start, end },
                STROKE,
                DEPTH
            ),
            [OverlayPrimitive3d::Line {
                from: pose.transform_point3(start),
                to: pose.transform_point3(end),
                stroke: STROKE,
                depth: DEPTH,
            }]
        );
    }

    #[test]
    fn sphere_keeps_three_orthogonal_rings_under_a_similarity_transform() {
        let center = Vec3::new(2.0, 3.0, 4.0);
        let rotation = Quat::from_rotation_y(0.7);
        let pose = Affine3A::from_scale_rotation_translation(Vec3::splat(2.0), rotation, center);
        let rings = collider_3d_primitives(
            pose,
            ColliderOverlay3d::Sphere { radius: 1.5 },
            STROKE,
            DEPTH,
        );
        assert_eq!(rings.len(), 3);
        for (ring, axis) in rings.into_iter().zip([Vec3::Z, Vec3::Y, Vec3::X]) {
            let OverlayPrimitive3d::Ring {
                center: drawn,
                normal,
                radius,
                stroke,
                depth,
            } = ring
            else {
                panic!("expected a sphere section ring");
            };
            assert_eq!(drawn, center);
            assert!(normal.abs_diff_eq(rotation * axis, 1.0e-6));
            assert!((radius - 3.0).abs() < 1.0e-6);
            assert_eq!((stroke, depth), (STROKE, DEPTH));
        }
    }

    #[test]
    fn transformed_sphere_sections_form_closed_curves_under_scale_and_shear() {
        let pose = Affine3A::from_mat3_translation(
            Mat3::from_cols(Vec3::X * 2.0, Vec3::X + Vec3::Y, Vec3::Z * 3.0),
            Vec3::new(2.0, 3.0, 4.0),
        );
        let primitives = collider_3d_primitives(
            pose,
            ColliderOverlay3d::Sphere { radius: 1.0 },
            STROKE,
            DEPTH,
        );
        let inverse = pose.inverse();
        assert_eq!(primitives.len(), 3 * RING_SEGMENTS);
        for (ring, normal_axis) in primitives
            .as_chunks::<RING_SEGMENTS>()
            .0
            .iter()
            .zip([2, 1, 0])
        {
            for (line, next) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                let OverlayPrimitive3d::Line { from, to, .. } = *line else {
                    panic!("expected a segment on an affine curve");
                };
                assert!(matches!(*next, OverlayPrimitive3d::Line { from, .. } if from == to));
                let local = inverse.transform_point3(from);
                assert!(local[normal_axis].abs() < 1.0e-6);
                assert!((local.length() - 1.0).abs() < 1.0e-6);
            }
        }
    }

    #[test]
    fn cylinder_and_cone_draw_the_caps_and_four_sides() {
        for (shape, cone, ring_count) in [
            (
                ColliderOverlay3d::Cylinder {
                    half_height: 2.0,
                    radius: 1.0,
                },
                false,
                2,
            ),
            (
                ColliderOverlay3d::Cone {
                    half_height: 2.0,
                    radius: 1.0,
                },
                true,
                1,
            ),
        ] {
            let primitives = collider_3d_primitives(Affine3A::IDENTITY, shape, STROKE, DEPTH);
            assert_eq!(primitives.len(), ring_count + 4);
            for (&ring, center) in primitives[..ring_count]
                .iter()
                .zip([Vec3::NEG_Y * 2.0, Vec3::Y * 2.0])
            {
                assert_eq!(
                    ring,
                    OverlayPrimitive3d::Ring {
                        center,
                        normal: Vec3::Y,
                        radius: 1.0,
                        stroke: STROKE,
                        depth: DEPTH
                    }
                );
            }
            for (line, axis) in primitives[ring_count..].iter().zip(RADIAL_AXES) {
                let base = axis - Vec3::Y * 2.0;
                let (from, to) = if cone {
                    (Vec3::Y * 2.0, base)
                } else {
                    (base, Vec3::Y * 2.0 + axis)
                };
                assert_eq!(
                    *line,
                    OverlayPrimitive3d::Line {
                        from,
                        to,
                        stroke: STROKE,
                        depth: DEPTH
                    }
                );
            }
        }
    }

    #[test]
    fn capsule_draws_two_hemispheres_about_the_cap_centers() {
        let shape = ColliderOverlay3d::Capsule {
            half_height: 2.0,
            radius: 1.0,
        };
        let primitives = collider_3d_primitives(Affine3A::IDENTITY, shape, STROKE, DEPTH);
        assert_eq!(primitives.len(), 2 + 4 + 4 * CAP_SEGMENTS);
        for (ring, y) in primitives[..2].iter().zip([-2.0, 2.0]) {
            assert_eq!(
                *ring,
                OverlayPrimitive3d::Ring {
                    center: Vec3::Y * y,
                    normal: Vec3::Y,
                    radius: 1.0,
                    stroke: STROKE,
                    depth: DEPTH
                }
            );
        }
        for (line, side) in primitives[2..6].iter().zip(RADIAL_AXES) {
            assert_eq!(
                *line,
                OverlayPrimitive3d::Line {
                    from: side - Vec3::Y * 2.0,
                    to: side + Vec3::Y * 2.0,
                    stroke: STROKE,
                    depth: DEPTH
                }
            );
        }
        for (arc, (plane_axis, sign)) in primitives[6..].as_chunks::<CAP_SEGMENTS>().0.iter().zip([
            (2, -1.0),
            (2, 1.0),
            (0, -1.0),
            (0, 1.0),
        ]) {
            let center = Vec3::Y * (2.0 * sign);
            let mut touches_pole = false;
            for line in arc {
                let OverlayPrimitive3d::Line { from, to, .. } = *line else {
                    panic!("expected a cap meridian segment");
                };
                for point in [from, to] {
                    assert!(point.y * sign >= 2.0);
                    assert_eq!(point[plane_axis], 0.0);
                    assert!(((point - center).length() - 1.0).abs() < 1.0e-6);
                    touches_pole |= (point.y * sign - 3.0).abs() < 1.0e-6;
                }
            }
            assert!(touches_pole);
        }
        assert_eq!(
            collider_3d_primitives(
                Affine3A::IDENTITY,
                ColliderOverlay3d::Capsule {
                    half_height: 0.0,
                    radius: 1.5,
                },
                STROKE,
                DEPTH,
            ),
            collider_3d_primitives(
                Affine3A::IDENTITY,
                ColliderOverlay3d::Sphere { radius: 1.5 },
                STROKE,
                DEPTH,
            )
        );
    }

    #[test]
    fn colliders_skip_singular_poses_and_invalid_dimensions() {
        let sphere = ColliderOverlay3d::Sphere { radius: 1.0 };
        for pose in [
            Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0)),
            Affine3A::from_translation(Vec3::splat(f32::NAN)),
            Affine3A::from_scale(Vec3::splat(f32::INFINITY)),
        ] {
            assert!(collider_3d_primitives(pose, sphere, STROKE, DEPTH).is_empty());
        }
        for shape in [
            ColliderOverlay3d::Box {
                half_extents: Vec3::new(1.0, 0.0, 1.0),
            },
            ColliderOverlay3d::Box {
                half_extents: Vec3::splat(f32::INFINITY),
            },
            ColliderOverlay3d::Sphere { radius: -1.0 },
            ColliderOverlay3d::Capsule {
                half_height: -0.5,
                radius: 1.0,
            },
            ColliderOverlay3d::Capsule {
                half_height: f32::NAN,
                radius: 1.0,
            },
            ColliderOverlay3d::Cylinder {
                half_height: 1.0,
                radius: 0.0,
            },
            ColliderOverlay3d::Cone {
                half_height: -1.0,
                radius: 1.0,
            },
            ColliderOverlay3d::Segment {
                start: Vec3::ZERO,
                end: Vec3::ZERO,
            },
            ColliderOverlay3d::Segment {
                start: Vec3::ZERO,
                end: Vec3::splat(f32::NAN),
            },
        ] {
            assert!(collider_3d_primitives(Affine3A::IDENTITY, shape, STROKE, DEPTH).is_empty());
        }
        let invalid_stroke = OverlayStroke::new(Color::WHITE, f32::NAN);
        assert!(
            collider_3d_primitives(Affine3A::IDENTITY, sphere, invalid_stroke, DEPTH).is_empty()
        );
    }

    #[test]
    fn bones_draw_a_collar_and_highlight_selection() {
        let parent = Vec3::new(1.0, 2.0, 3.0);
        let child = parent + Vec3::Y * 10.0;
        let normal = BoneOverlay3d {
            parent,
            child,
            selected: false,
        };
        let idle = skeleton_3d_primitives(&[normal], DEPTH);
        let selected = skeleton_3d_primitives(
            &[BoneOverlay3d {
                selected: true,
                ..normal
            }],
            DEPTH,
        );
        assert_eq!(idle.len(), 12);
        assert_eq!(selected.len(), 12);
        let collar_center = parent + Vec3::Y * 2.0;
        let mut collar = Vec::new();
        for (edges, highlighted) in idle
            .as_chunks::<3>()
            .0
            .iter()
            .zip(selected.as_chunks::<3>().0.iter())
        {
            let [
                OverlayPrimitive3d::Line {
                    from,
                    to: corner,
                    stroke,
                    depth,
                },
                OverlayPrimitive3d::Line {
                    from: to_child,
                    to: tip,
                    ..
                },
                OverlayPrimitive3d::Line {
                    from: rim_start,
                    to: rim_end,
                    ..
                },
            ] = edges
            else {
                panic!("expected three edges at each collar corner");
            };
            assert_eq!(
                (*from, *to_child, *tip, *rim_start, *depth),
                (parent, *corner, child, *corner, DEPTH)
            );
            assert_eq!((corner.y, rim_end.y), (collar_center.y, collar_center.y));
            assert!(((*corner - collar_center).length() - 1.0).abs() < 1.0e-6);
            assert!(((*rim_end - *corner).length() - 2.0_f32.sqrt()).abs() < 1.0e-6);
            let OverlayPrimitive3d::Line {
                from: selected_from,
                to: selected_corner,
                stroke: selected_stroke,
                ..
            } = highlighted[0]
            else {
                panic!("expected a highlighted edge");
            };
            assert_eq!((selected_from, selected_corner), (parent, *corner));
            assert!(selected_stroke.width_px > stroke.width_px);
            assert_ne!(selected_stroke.color, stroke.color);
            collar.push(*corner);
        }
        assert_eq!(collar.into_iter().sum::<Vec3>() / 4.0, collar_center);

        let mixed = skeleton_3d_primitives(
            &[
                BoneOverlay3d {
                    selected: true,
                    ..normal
                },
                normal,
            ],
            DEPTH,
        );
        assert_eq!(&mixed[..12], idle.as_slice());
        assert_eq!(&mixed[12..], selected.as_slice());
    }

    #[test]
    fn short_bones_keep_a_joint_marker_and_nonfinite_bones_are_skipped() {
        let parent = Vec3::ONE;
        let invalid = BoneOverlay3d {
            parent,
            child: Vec3::splat(f32::NAN),
            selected: false,
        };
        for child in [parent, parent + Vec3::X * 1.0e-6] {
            let joint = BoneOverlay3d {
                parent,
                child,
                selected: true,
            };
            let primitives = skeleton_3d_primitives(&[invalid, joint], DEPTH);
            assert_eq!(primitives.len(), 3);
            for (line, axis) in primitives.into_iter().zip(AXES) {
                let OverlayPrimitive3d::Line {
                    from, to, depth, ..
                } = line
                else {
                    panic!("expected a joint marker segment");
                };
                assert!(((from + to) * 0.5).abs_diff_eq(parent, 1.0e-6));
                assert!((to - from).abs_diff_eq(axis * 0.05, 1.0e-6));
                assert_eq!(depth, DEPTH);
            }
        }
    }

    #[test]
    fn navmesh_fills_faces_and_classifies_their_undirected_perimeters() {
        let vertices = [
            Vec3::ZERO,
            Vec3::X,
            Vec3::X + Vec3::Z,
            Vec3::Z,
            Vec3::X * 2.0,
            Vec3::splat(f32::NAN),
        ];
        let polygons: &[&[u32]] = &[
            &[0, 1, 2, 3],
            &[2, 1, 4],
            &[0, 1, u32::MAX],
            &[1, 4, 5],
            &[0, 3, 0],
            &[0, 4],
        ];
        let y_offset = 0.125;
        let fill = Color::rgba(0.1, 0.8, 0.2, 0.35);
        let interior = OverlayStroke::new(Color::rgb(0.0, 0.5, 1.0), 1.0);
        let primitives =
            navmesh_3d_primitives(&vertices, polygons, fill, interior, STROKE, y_offset, DEPTH);
        assert_eq!(
            primitives,
            NavMeshOverlay3d {
                vertices: &vertices,
                polygons
            }
            .primitives(fill, interior, STROKE, y_offset, DEPTH)
        );

        let point = |index: usize| vertices[index] + Vec3::Y * y_offset;
        assert_eq!(primitives.len(), 9);
        assert_eq!(
            primitives[..3],
            [[0, 1, 2], [0, 2, 3], [2, 1, 4]].map(|indices| OverlayPrimitive3d::Triangle {
                corners: indices.map(point),
                color: fill,
                depth: DEPTH,
            })
        );
        for (line, (a, b, stroke)) in primitives[3..].iter().zip([
            (1, 2, interior),
            (0, 1, STROKE),
            (0, 3, STROKE),
            (1, 4, STROKE),
            (2, 3, STROKE),
            (2, 4, STROKE),
        ]) {
            assert_eq!(
                *line,
                OverlayPrimitive3d::Line {
                    from: point(a),
                    to: point(b),
                    stroke,
                    depth: DEPTH
                }
            );
        }
    }

    #[test]
    fn navmesh_skips_degenerate_triangles_and_counts_an_edge_once_per_polygon() {
        let vertices = [Vec3::ZERO, Vec3::X, Vec3::X * 2.0, Vec3::Z];
        let polygons: &[&[u32]] = &[&[0, 1, 0, 1, 2, 3, 3]];
        let primitives = navmesh_3d_primitives(
            &vertices,
            polygons,
            Color::WHITE,
            OverlayStroke::new(Color::BLACK, 1.0),
            STROKE,
            0.0,
            DEPTH,
        );
        assert_eq!(primitives.len(), 5);
        assert_eq!(
            primitives[0],
            OverlayPrimitive3d::Triangle {
                corners: [vertices[0], vertices[2], vertices[3]],
                color: Color::WHITE,
                depth: DEPTH,
            }
        );
        assert!(primitives[1..].iter().all(|line| matches!(line, OverlayPrimitive3d::Line { from, to, stroke, .. } if from != to && *stroke == STROKE)));
        assert!(
            navmesh_3d_primitives(
                &vertices,
                polygons,
                Color::WHITE,
                STROKE,
                STROKE,
                f32::NAN,
                DEPTH
            )
            .is_empty()
        );
    }

    #[test]
    fn directional_light_emits_four_parallel_arrows_from_its_ring() {
        let position = Vec3::new(2.0, 3.0, 4.0);
        let color = Color::rgb(0.9, 0.7, 0.1);
        let primitives = light_3d_primitives(
            LightOverlay3d::Directional {
                position,
                direction: Vec3::NEG_Z * 7.0,
                color,
                length: 10.0,
            },
            DEPTH,
        );
        assert_eq!(primitives.len(), 5);
        assert_eq!(
            primitives[0],
            OverlayPrimitive3d::Ring {
                center: position,
                normal: Vec3::NEG_Z,
                radius: 2.0,
                stroke: OverlayStroke::new(color, 1.5),
                depth: DEPTH,
            }
        );
        let mut origins = Vec::new();
        for &arrow in &primitives[1..] {
            let OverlayPrimitive3d::Arrow {
                origin,
                direction,
                length,
                head_length,
                head_radius,
                color: drawn,
                depth,
                ..
            } = arrow
            else {
                panic!("expected a directional ray with an arrowhead");
            };
            assert_eq!(
                (direction, length, drawn, depth),
                (Vec3::NEG_Z, 10.0, color, DEPTH)
            );
            assert!(head_length > 0.0 && head_length < length && head_radius > 0.0);
            assert_eq!(origin.z, position.z);
            assert_eq!((origin - position).length(), 2.0);
            assert!(!origins.contains(&origin));
            origins.push(origin);
        }
        assert_eq!(origins.into_iter().sum::<Vec3>() / 4.0, position);
    }

    #[test]
    fn point_light_draws_range_rings_and_a_center_cross() {
        let position = Vec3::new(2.0, 3.0, 4.0);
        let color = Color::rgb(0.25, 0.5, 1.0);
        let primitives = light_3d_primitives(
            LightOverlay3d::Point {
                position,
                range: 5.0,
                color,
            },
            DEPTH,
        );
        assert_eq!(primitives.len(), 6);
        let stroke = OverlayStroke::new(color, 1.5);
        for (i, axis) in AXES.into_iter().enumerate() {
            assert_eq!(
                primitives[i],
                OverlayPrimitive3d::Ring {
                    center: position,
                    normal: axis,
                    radius: 5.0,
                    stroke,
                    depth: DEPTH
                }
            );
            assert_eq!(
                primitives[i + 3],
                OverlayPrimitive3d::Line {
                    from: position - axis * 0.5,
                    to: position + axis * 0.5,
                    stroke,
                    depth: DEPTH
                }
            );
        }
    }

    #[test]
    fn spot_cone_rims_follow_the_light_range_and_inner_falloff() {
        let position = Vec3::new(1.0, 2.0, 3.0);
        let color = Color::rgba(1.0, 0.75, 0.25, 0.8);
        let outer_angle = PI / 3.0;
        let spot = |inner_angle| LightOverlay3d::Spot {
            position,
            direction: Vec3::Y * 2.0,
            range: 4.0,
            inner_angle,
            outer_angle,
            color,
        };
        let primitives = light_3d_primitives(spot(PI / 6.0), DEPTH);
        assert_eq!(primitives.len(), 6);
        for (index, y, radius, alpha) in [
            (0, 2.0, 2.0 * 3.0_f32.sqrt(), 0.8),
            (5, 2.0 * 3.0_f32.sqrt(), 2.0, 0.4),
        ] {
            let OverlayPrimitive3d::Ring {
                center,
                normal,
                radius: drawn,
                stroke,
                depth,
            } = primitives[index]
            else {
                panic!("expected a spot cone rim");
            };
            assert!(center.abs_diff_eq(position + Vec3::Y * y, 1.0e-6));
            assert!((drawn - radius).abs() < 1.0e-6);
            assert_eq!(
                (normal, stroke.color, depth),
                (Vec3::Y, Color { a: alpha, ..color }, DEPTH)
            );
        }
        for &line in &primitives[1..5] {
            let OverlayPrimitive3d::Line {
                from,
                to,
                stroke,
                depth,
            } = line
            else {
                panic!("expected a spot ray");
            };
            assert_eq!((from, stroke.color, depth), (position, color, DEPTH));
            assert!((to.y - position.y - 2.0).abs() < 1.0e-6);
            assert!(((to - from).length() - 4.0).abs() < 1.0e-6);
        }
        for angle in [0.0, -0.5, outer_angle, FRAC_PI_2, f32::NAN] {
            assert_eq!(light_3d_primitives(spot(angle), DEPTH), primitives[..5]);
        }
    }

    #[test]
    fn invalid_light_geometry_is_skipped() {
        for light in [
            LightOverlay3d::Directional {
                position: Vec3::ZERO,
                direction: Vec3::ZERO,
                color: Color::WHITE,
                length: 1.0,
            },
            LightOverlay3d::Directional {
                position: Vec3::ZERO,
                direction: Vec3::X,
                color: Color::WHITE,
                length: f32::INFINITY,
            },
            LightOverlay3d::Point {
                position: Vec3::splat(f32::NAN),
                range: 1.0,
                color: Color::WHITE,
            },
            LightOverlay3d::Point {
                position: Vec3::ONE,
                range: -1.0,
                color: Color::WHITE,
            },
            LightOverlay3d::Point {
                position: Vec3::ONE,
                range: 1.0,
                color: Color::rgb(f32::NAN, 1.0, 1.0),
            },
        ] {
            assert!(light_3d_primitives(light, DEPTH).is_empty());
        }
        for (direction, outer_angle) in [
            (Vec3::splat(f32::NAN), 1.0),
            (Vec3::Z, 0.0),
            (Vec3::Z, 2.0),
            (Vec3::Z, f32::NAN),
        ] {
            let spot = LightOverlay3d::Spot {
                position: Vec3::ZERO,
                direction,
                range: 1.0,
                inner_angle: 0.0,
                outer_angle,
                color: Color::WHITE,
            };
            assert!(light_3d_primitives(spot, DEPTH).is_empty());
        }
    }

    #[test]
    fn camera_frusta_cover_finite_reverse_z_and_cap_infinite_far_planes() {
        for (projection, near, far_z, far_distance) in [
            (
                directx::perspective(FRAC_PI_2, 1.0, 32.0, 0.125),
                0.125,
                0.0,
                32.0,
            ),
            (
                directx::perspective(FRAC_PI_2, 1.0, 20_000.0, 0.01),
                0.01,
                0.0,
                20_000.0,
            ),
            (
                directx::orthographic(-4.0, 4.0, -3.0, 3.0, 32.0, 0.125),
                0.125,
                0.0,
                32.0,
            ),
            (
                directx::perspective_infinite_reverse(FRAC_PI_2, 1.0, 0.125),
                0.125,
                0.001,
                125.0,
            ),
        ] {
            let inverse = projection.inverse();
            let expected = [OverlayPrimitive3d::BoxWire {
                min: Vec3::new(-1.0, -1.0, far_z),
                max: Vec3::ONE,
                transform: inverse,
                stroke: STROKE,
                depth: DEPTH,
            }];
            assert_eq!(
                camera_frustum_3d_primitives(inverse, STROKE, DEPTH),
                expected
            );
            assert_eq!(
                camera_frustum_3d_primitives(-inverse, STROKE, DEPTH),
                expected
            );
            for (z, distance) in [(1.0, near), (far_z, far_distance)] {
                let tolerance = 1.0e-4_f32.max(distance * 1.0e-3);
                for x in [-1.0, 1.0] {
                    for y in [-1.0, 1.0] {
                        let corner = inverse.project_point3(Vec3::new(x, y, z));
                        assert!(corner.is_finite());
                        assert!((corner.z + distance).abs() < tolerance);
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_frusta_cannot_emit_nonfinite_or_mixed_sign_corners() {
        let mixed_w = Mat4::from_cols(Vec4::X, Vec4::Y, Vec4::Z - 2.0 * Vec4::W, Vec4::W);
        let nonfinite = Mat4::from_translation(Vec3::splat(f32::NAN));
        for inverse in [Mat4::ZERO, mixed_w, nonfinite] {
            assert!(camera_frustum_3d_primitives(inverse, STROKE, DEPTH).is_empty());
        }
    }

    fn assert_all_primitives_finite(primitives: &[OverlayPrimitive3d]) {
        assert!(!primitives.is_empty());
        for primitive in primitives {
            match *primitive {
                OverlayPrimitive3d::Line {
                    from, to, stroke, ..
                } => {
                    assert!(from.is_finite() && to.is_finite() && from != to);
                    assert!(stroke.width_px.is_finite() && stroke.width_px > 0.0);
                }
                OverlayPrimitive3d::Ring {
                    center,
                    normal,
                    radius,
                    stroke,
                    ..
                } => {
                    assert!(
                        center.is_finite()
                            && normal.is_finite()
                            && radius.is_finite()
                            && radius > 0.0
                    );
                    assert!(stroke.width_px.is_finite() && stroke.width_px > 0.0);
                }
                OverlayPrimitive3d::Arrow {
                    origin,
                    direction,
                    length,
                    head_length,
                    head_radius,
                    ..
                } => {
                    assert!(origin.is_finite() && direction.is_finite());
                    assert!(length.is_finite() && length > 0.0);
                    assert!(head_length.is_finite() && head_radius.is_finite());
                }
                OverlayPrimitive3d::BoxWire {
                    min,
                    max,
                    transform,
                    ..
                } => {
                    assert!(min.is_finite() && max.is_finite() && transform.is_finite());
                }
                _ => {}
            }
        }
    }

    #[test]
    fn joint_overlay_emits_finite_anchors_axis_and_angular_limits_and_rejects_invalid() {
        let primitives = joint_3d_primitives(
            JointOverlay3d {
                anchor_a: Vec3::new(0.0, 1.0, 0.0),
                anchor_b: Vec3::new(0.5, 1.0, 0.0),
                axis: Vec3::Y,
                angular_limits: Some((-FRAC_PI_2, FRAC_PI_2)),
                scale: 0.6,
                selected: true,
            },
            DEPTH,
        );
        assert_all_primitives_finite(&primitives);
        assert!(primitives.iter().any(|p| matches!(
            p,
            OverlayPrimitive3d::Arrow { direction, .. }
                if direction.abs_diff_eq(Vec3::Y, 1e-6)
        )));

        assert!(
            joint_3d_primitives(
                JointOverlay3d {
                    anchor_a: Vec3::ZERO,
                    anchor_b: Vec3::X,
                    axis: Vec3::ZERO,
                    angular_limits: None,
                    scale: 0.5,
                    selected: false,
                },
                DEPTH
            )
            .is_empty()
        );
        assert!(
            joint_3d_primitives(
                JointOverlay3d {
                    anchor_a: Vec3::splat(f32::NAN),
                    anchor_b: Vec3::X,
                    axis: Vec3::Y,
                    angular_limits: None,
                    scale: 0.5,
                    selected: false,
                },
                DEPTH
            )
            .is_empty()
        );
    }

    #[test]
    fn character_clearance_and_doorway_overlays_color_green_vs_red_with_finite_geometry() {
        let clear_primitives = character_clearance_3d_primitives(
            CharacterClearanceOverlay3d {
                center: Vec3::new(0.0, 0.95, 0.0),
                half_height: 0.5,
                radius: 0.45,
                clear: true,
                clearance_deficit: 0.0,
                contact_point: None,
                contact_normal: None,
                block_kind: None,
            },
            DEPTH,
        );
        assert_all_primitives_finite(&clear_primitives);
        assert!(clear_primitives.iter().any(|p| matches!(
            p,
            OverlayPrimitive3d::Ring { stroke, .. } if stroke.color.g > stroke.color.r
        )));

        let blocked_primitives = character_clearance_3d_primitives(
            CharacterClearanceOverlay3d {
                center: Vec3::new(0.0, 0.95, 0.0),
                half_height: 0.5,
                radius: 0.45,
                clear: false,
                clearance_deficit: 0.15,
                contact_point: Some(Vec3::new(-0.35, 0.95, 0.0)),
                contact_normal: Some(Vec3::X),
                block_kind: Some(ClearanceBlockKind3d::Radius),
            },
            DEPTH,
        );
        assert_all_primitives_finite(&blocked_primitives);
        assert!(blocked_primitives.len() > clear_primitives.len());
        assert!(blocked_primitives.iter().any(|p| matches!(
            p,
            OverlayPrimitive3d::Ring { stroke, .. } if stroke.color.r > stroke.color.g
        )));
        assert!(blocked_primitives.iter().any(|p| matches!(
            p,
            OverlayPrimitive3d::Arrow { origin, direction, .. }
                if origin.abs_diff_eq(Vec3::new(-0.35, 0.95, 0.0), 1e-6)
                    && direction.abs_diff_eq(Vec3::X, 1e-6)
        )));

        let walkable_door = doorway_callout_3d_primitives(
            DoorwayCalloutOverlay3d {
                center: Vec3::ZERO,
                width_axis: Vec3::X,
                opening_width: 1.2,
                opening_height: 2.1,
                required_width: 0.9,
                required_height: 1.9,
                walkable: true,
            },
            DEPTH,
        );
        assert_all_primitives_finite(&walkable_door);
        assert_eq!(walkable_door.len(), 4);

        let blocked_door = doorway_callout_3d_primitives(
            DoorwayCalloutOverlay3d {
                center: Vec3::ZERO,
                width_axis: Vec3::X,
                opening_width: 0.7,
                opening_height: 1.65,
                required_width: 0.9,
                required_height: 1.9,
                walkable: false,
            },
            DEPTH,
        );
        assert_all_primitives_finite(&blocked_door);
        assert!(blocked_door.len() > walkable_door.len());
    }
}
