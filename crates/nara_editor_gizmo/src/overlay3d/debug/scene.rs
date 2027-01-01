use super::*;
use std::collections::BTreeMap;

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
