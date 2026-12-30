//! Shape contacts, segment distances and separating-axis overlap tests.
use super::{LocalColliderShape3d, LocalCylinder3d, SurfaceContact, Vec3, project_axes};

fn radial_contact(point: Vec3, center: Vec3, radius: f32) -> SurfaceContact {
    let diff = point - center;
    let dist = diff.length();
    let normal = if dist > 1.0e-6 { diff / dist } else { Vec3::Y };
    SurfaceContact {
        signed_distance: dist - radius,
        closest_point: center + normal * radius,
        outward_normal: normal,
    }
}

fn point_to_shape(point: Vec3, shape: &LocalColliderShape3d) -> SurfaceContact {
    match *shape {
        LocalColliderShape3d::Obb {
            center,
            axes,
            half_extents,
        } => {
            let local = project_axes(point - center, axes);
            let clamped = local.clamp(-half_extents, half_extents);
            let closest_world =
                center + axes[0] * clamped.x + axes[1] * clamped.y + axes[2] * clamped.z;
            let diff = point - closest_world;
            let dist_sq = diff.length_squared();
            if dist_sq > 1.0e-12 {
                let dist = dist_sq.sqrt();
                SurfaceContact {
                    signed_distance: dist,
                    closest_point: closest_world,
                    outward_normal: diff / dist,
                }
            } else {
                // Inside or on the surface: push out along the shallowest face normal.
                let margins = [
                    half_extents.x - local.x.abs(),
                    half_extents.y - local.y.abs(),
                    half_extents.z - local.z.abs(),
                ];
                let mut best_axis = 0;
                if margins[1] < margins[best_axis] {
                    best_axis = 1;
                }
                if margins[2] < margins[best_axis] {
                    best_axis = 2;
                }
                let sign = if local[best_axis] >= 0.0 { 1.0 } else { -1.0 };
                let normal = axes[best_axis] * sign;
                let depth = margins[best_axis].max(0.0);
                SurfaceContact {
                    signed_distance: -depth,
                    closest_point: point + normal * depth,
                    outward_normal: normal,
                }
            }
        }
        LocalColliderShape3d::Sphere { center, radius } => radial_contact(point, center, radius),
        LocalColliderShape3d::Capsule { a, b, radius } => {
            radial_contact(point, closest_point_on_segment(point, a, b), radius)
        }
        LocalColliderShape3d::Cylinder(LocalCylinder3d {
            center,
            axes,
            half_height,
            radius,
        }) => {
            let [x, y, z] = project_axes(point - center, axes).to_array();
            let radial = (x * x + z * z).sqrt();
            let dr = radial - radius;
            let dy = y.abs() - half_height;
            let clamped_y = y.clamp(-half_height, half_height);
            let radial_dir = if radial > 1.0e-6 {
                (axes[0] * x + axes[2] * z) / radial
            } else {
                axes[0]
            };
            if dr > 0.0 || dy > 0.0 {
                let clamped_r = radial.min(radius);
                let closest_world = center + radial_dir * clamped_r + axes[1] * clamped_y;
                let diff = point - closest_world;
                let dist = diff.length();
                let normal = if dist > 1.0e-6 {
                    diff / dist
                } else if dy >= dr {
                    axes[1] * if y >= 0.0 { 1.0 } else { -1.0 }
                } else {
                    radial_dir
                };
                SurfaceContact {
                    signed_distance: dist,
                    closest_point: closest_world,
                    outward_normal: normal,
                }
            } else if dr > dy {
                // Closer to side wall than cap.
                let depth = -dr;
                SurfaceContact {
                    signed_distance: dr,
                    closest_point: point + radial_dir * depth,
                    outward_normal: radial_dir,
                }
            } else {
                let sign = if y >= 0.0 { 1.0 } else { -1.0 };
                let normal = axes[1] * sign;
                let depth = -dy;
                SurfaceContact {
                    signed_distance: dy,
                    closest_point: point + normal * depth,
                    outward_normal: normal,
                }
            }
        }
    }
}

fn closest_point_on_segment(point: Vec3, a: Vec3, b: Vec3) -> Vec3 {
    let ab = b - a;
    let len_sq = ab.length_squared();
    if len_sq <= 1.0e-12 {
        return a;
    }
    let t = ((point - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    a + ab * t
}

fn closest_points_between_segments(a0: Vec3, a1: Vec3, b0: Vec3, b1: Vec3) -> (Vec3, Vec3) {
    let d1 = a1 - a0;
    let d2 = b1 - b0;
    let r = a0 - b0;
    let a = d1.dot(d1);
    let e = d2.dot(d2);
    let f = d2.dot(r);
    let (s, t) = if a <= 1.0e-12 && e <= 1.0e-12 {
        (0.0, 0.0)
    } else if a <= 1.0e-12 {
        (0.0, (f / e).clamp(0.0, 1.0))
    } else {
        let c = d1.dot(r);
        if e <= 1.0e-12 {
            ((-c / a).clamp(0.0, 1.0), 0.0)
        } else {
            let b = d1.dot(d2);
            let denom = a * e - b * b;
            let mut s = if denom != 0.0 {
                ((b * f - c * e) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut t = (b * s + f) / e;
            if t < 0.0 {
                t = 0.0;
                s = (-c / a).clamp(0.0, 1.0);
            } else if t > 1.0 {
                t = 1.0;
                s = ((b - c) / a).clamp(0.0, 1.0);
            }
            (s, t)
        }
    };
    (a0 + d1 * s, b0 + d2 * t)
}

pub(super) fn segment_to_shape(
    seg_a: Vec3,
    seg_b: Vec3,
    shape: &LocalColliderShape3d,
) -> (Vec3, SurfaceContact) {
    if (seg_b - seg_a).length_squared() <= 1.0e-12 {
        return (seg_a, point_to_shape(seg_a, shape));
    }
    let eval = |t: f32| {
        let pt = seg_a.lerp(seg_b, t);
        (pt, point_to_shape(pt, shape))
    };
    match *shape {
        LocalColliderShape3d::Sphere { center, .. } => {
            let pt = closest_point_on_segment(center, seg_a, seg_b);
            (pt, point_to_shape(pt, shape))
        }
        LocalColliderShape3d::Capsule { a, b, radius } => {
            let (p_seg, p_other) = closest_points_between_segments(seg_a, seg_b, a, b);
            (p_seg, radial_contact(p_seg, p_other, radius))
        }
        LocalColliderShape3d::Obb {
            center,
            axes,
            half_extents,
        } => {
            let mut best = eval(0.0);
            let mut consider = |t: f32| {
                let cand = eval(t.clamp(0.0, 1.0));
                if cand.1.signed_distance < best.1.signed_distance {
                    best = cand;
                }
            };
            consider(1.0);
            consider(0.5);

            // Check exact local-slab plane crossings and interior overlap interval.
            let la = project_axes(seg_a - center, axes);
            let lb = project_axes(seg_b - center, axes);
            let ld = lb - la;
            let mut t_enter = 0.0_f32;
            let mut t_exit = 1.0_f32;
            for axis in 0..3 {
                let h = half_extents[axis];
                if ld[axis].abs() > 1.0e-8 {
                    let t0 = (-h - la[axis]) / ld[axis];
                    let t1 = (h - la[axis]) / ld[axis];
                    consider(t0);
                    consider(t1);
                    t_enter = t_enter.max(t0.min(t1));
                    t_exit = t_exit.min(t0.max(t1));
                } else if !(-h..=h).contains(&la[axis]) {
                    t_enter = 2.0;
                    t_exit = -1.0;
                }
            }
            if t_enter <= t_exit {
                consider(t_enter);
                consider(t_exit);
                consider(0.5 * (t_enter + t_exit));
            }

            // Preserve midpoint-first ties for the box slab candidates.
            let [fc, fd, mid] = golden_section(eval);
            closest_contact(best, [mid, fc, fd])
        }
        LocalColliderShape3d::Cylinder(_) => closest_contact(
            eval(0.0),
            [eval(1.0)].into_iter().chain(golden_section(eval)),
        ),
    }
}

type SegmentContact = (Vec3, SurfaceContact);

fn closest_contact(
    mut best: SegmentContact,
    candidates: impl IntoIterator<Item = SegmentContact>,
) -> SegmentContact {
    for candidate in candidates {
        if candidate.1.signed_distance < best.1.signed_distance {
            best = candidate;
        }
    }
    best
}

/// Return both interior samples and the midpoint so each shape keeps its tie order.
fn golden_section(eval: impl Fn(f32) -> SegmentContact) -> [SegmentContact; 3] {
    const INV_PHI: f32 = 0.618_033_95;
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    let mut c = hi - INV_PHI * (hi - lo);
    let mut d = lo + INV_PHI * (hi - lo);
    let mut fc = eval(c);
    let mut fd = eval(d);
    for _ in 0..32 {
        if fc.1.signed_distance <= fd.1.signed_distance {
            hi = d;
            d = c;
            fd = fc;
            c = hi - INV_PHI * (hi - lo);
            fc = eval(c);
        } else {
            lo = c;
            c = d;
            fc = fd;
            d = lo + INV_PHI * (hi - lo);
            fd = eval(d);
        }
    }
    [fc, fd, eval(0.5 * (lo + hi))]
}

pub(super) fn shapes_overlap_depth(a: &LocalColliderShape3d, b: &LocalColliderShape3d) -> f32 {
    use LocalColliderShape3d::{Capsule, Cylinder, Obb, Sphere};
    match (*a, *b) {
        (
            Sphere {
                center: ca,
                radius: ra,
            },
            Sphere {
                center: cb,
                radius: rb,
            },
        ) => (ra + rb) - (ca - cb).length(),
        (Sphere { center, radius }, other) | (other, Sphere { center, radius }) => {
            radius - point_to_shape(center, &other).signed_distance
        }
        (Capsule { a, b, radius }, other) | (other, Capsule { a, b, radius }) => {
            radius - segment_to_shape(a, b, &other).1.signed_distance
        }
        (
            Obb {
                center: ca,
                axes: aa,
                half_extents: ha,
            },
            Obb {
                center: cb,
                axes: ab,
                half_extents: hb,
            },
        ) => obb_obb_overlap_depth(ca, aa, ha, cb, ab, hb),
        (Cylinder(a), Cylinder(b)) => cylinder_cylinder_overlap_depth(a, b),
        (
            Cylinder(c),
            Obb {
                center,
                axes,
                half_extents,
            },
        )
        | (
            Obb {
                center,
                axes,
                half_extents,
            },
            Cylinder(c),
        ) => obb_obb_overlap_depth(
            c.center,
            c.axes,
            c.half_extents(),
            center,
            axes,
            half_extents,
        ),
    }
}

fn cylinder_cylinder_overlap_depth(a: LocalCylinder3d, b: LocalCylinder3d) -> f32 {
    let obb_depth = obb_obb_overlap_depth(
        a.center,
        a.axes,
        a.half_extents(),
        b.center,
        b.axes,
        b.half_extents(),
    );
    if obb_depth <= 0.0 {
        return obb_depth;
    }

    let axis_a = a.axes[1];
    let axis_b = b.axes[1];
    let dot = axis_a.dot(axis_b);
    if dot.abs() >= 0.9999 {
        let aligned_b = if dot >= 0.0 { axis_b } else { -axis_b };
        let axis = (axis_a + aligned_b).try_normalize().unwrap_or(axis_a);
        let delta = b.center - a.center;
        let axial_offset = delta.dot(axis);
        let axial_overlap = (a.half_height + b.half_height) - axial_offset.abs();
        let radial_dist = (delta - axis * axial_offset).length();
        let radial_overlap = (a.radius + b.radius) - radial_dist;
        return if axial_overlap <= 0.0 && radial_overlap <= 0.0 {
            -(-axial_overlap).hypot(-radial_overlap)
        } else {
            axial_overlap.min(radial_overlap)
        };
    }

    obb_depth
}

fn obb_obb_overlap_depth(
    ca: Vec3,
    axes_a: [Vec3; 3],
    ha: Vec3,
    cb: Vec3,
    axes_b: [Vec3; 3],
    hb: Vec3,
) -> f32 {
    let delta = cb - ca;
    let mut min_overlap = f32::INFINITY;
    let mut test_axis = |axis: Vec3| -> bool {
        let len_sq = axis.length_squared();
        if len_sq < 1.0e-10 {
            return true;
        }
        let n = axis / len_sq.sqrt();
        let projection = |half: Vec3, axes: [Vec3; 3]| {
            half.x * axes[0].dot(n).abs()
                + half.y * axes[1].dot(n).abs()
                + half.z * axes[2].dot(n).abs()
        };
        let proj_a = projection(ha, axes_a);
        let proj_b = projection(hb, axes_b);
        let dist = delta.dot(n).abs();
        let overlap = (proj_a + proj_b) - dist;
        if overlap < min_overlap {
            min_overlap = overlap;
        }
        overlap > 0.0
    };

    let cross_axes = axes_a.into_iter().flat_map(|a| axes_b.map(|b| a.cross(b)));
    for axis in axes_a.into_iter().chain(axes_b).chain(cross_axes) {
        if !test_axis(axis) {
            break;
        }
    }
    min_overlap
}
