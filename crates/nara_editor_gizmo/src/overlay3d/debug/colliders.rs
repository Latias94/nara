use super::*;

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
