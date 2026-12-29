use crate::pose::space::{EPS, perpendicular};
use afterpose::spring_bone::{ColliderShape, ResolvedCollider};
use nara_core::{Affine3A, Vec3};
use std::f32::consts::{PI, TAU};

/// Evaluates the signed clearance from `point` (with `hit_radius`) to one resolved collider.
#[inline]
fn single_collider_clearance(point: Vec3, hit_radius: f32, collider: &ResolvedCollider) -> f32 {
    let hit = hit_radius.max(0.0);
    match collider.shape {
        ColliderShape::Sphere {
            offset,
            radius,
            inside,
        } => {
            let dist = point.distance(offset);
            if inside {
                (radius - hit) - dist
            } else {
                dist - (radius + hit)
            }
        }
        ColliderShape::Capsule {
            head,
            tail,
            radius,
            inside,
        } => {
            let ab = tail - head;
            let ab_len_sq = ab.length_squared();
            let t = if ab_len_sq > 1e-12 {
                ((point - head).dot(ab) / ab_len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dist = point.distance(head + ab * t);
            if inside {
                (radius - hit) - dist
            } else {
                dist - (radius + hit)
            }
        }
        ColliderShape::HalfSpacePlane { offset, normal } => (point - offset).dot(normal) - hit,
        _ => {
            let pushed = collider.resolve_point(point, hit, Vec3::Y);
            let delta = pushed - point;
            let len = delta.length();
            if len > EPS { -len } else { 0.0 }
        }
    }
}

/// Evaluates the minimum signed clearance from `point` (with `hit_radius`) to all resolved
/// colliders.
pub(super) fn min_collider_clearance(
    point: Vec3,
    hit_radius: f32,
    colliders: &[ResolvedCollider],
) -> f32 {
    colliders
        .iter()
        .map(|c| single_collider_clearance(point, hit_radius, c))
        .fold(f32::INFINITY, f32::min)
}

/// Numerically stable angle in `[0, PI]` between two unit directions, avoiding cosine
/// precision loss for zero and near-zero cone angles.
#[inline]
pub(super) fn unit_angle_between(a: Vec3, b: Vec3) -> f32 {
    2.0 * (0.5 * (a - b).length()).clamp(0.0, 1.0).asin()
}

#[inline]
fn clamp_to_cone(dir: Vec3, rest_dir: Vec3, max_angle: f32) -> Vec3 {
    if max_angle >= PI - 1e-4 {
        return dir;
    }
    if max_angle <= 1e-6 {
        return rest_dir;
    }
    if unit_angle_between(dir, rest_dir) <= max_angle {
        return dir;
    }
    let tangent = dir - rest_dir * dir.dot(rest_dir);
    let side = tangent
        .try_normalize()
        .unwrap_or_else(|| perpendicular(rest_dir));
    let (s, c) = max_angle.sin_cos();
    (rest_dir * c + side * s).normalize()
}

#[inline]
fn is_better_candidate(cand_clear: f32, cand_align: f32, best_clear: f32, best_align: f32) -> bool {
    let cand_ok = cand_clear >= -1e-6;
    let best_ok = best_clear >= -1e-6;
    if cand_ok && !best_ok {
        true
    } else if !cand_ok && best_ok {
        false
    } else if cand_ok {
        cand_align > best_align + 1e-7
            || ((cand_align - best_align).abs() <= 1e-7 && cand_clear > best_clear)
    } else {
        cand_clear > best_clear + 1e-7
            || ((cand_clear - best_clear).abs() <= 1e-7 && cand_align > best_align)
    }
}

/// Moves `dir` on the parent-space length sphere to clear a single resolved collider using
/// pulled-back gradient marching + bisection (matching `afterpose`'s `lock_contact`), with
/// full 4-axis orthogonal tangent escape whenever the push normal is zero or collinear.
#[allow(clippy::too_many_arguments)]
fn lock_single_collider(
    dir: Vec3,
    tip_dir: Vec3,
    rest_dir: Vec3,
    max_angle: f32,
    joint_pivot: Affine3A,
    length: f32,
    hit_radius: f32,
    collider: &ResolvedCollider,
) -> Vec3 {
    let clearance = |d: Vec3| -> f32 {
        let p = joint_pivot.transform_point3(d * length);
        single_collider_clearance(p, hit_radius, collider)
    };
    let c0 = clearance(dir);
    if c0 >= -1e-6 {
        return dir;
    }
    let p = joint_pivot.transform_point3(dir * length);
    let fallback = joint_pivot.transform_vector3(dir);
    let push = collider.resolve_point(p, hit_radius, fallback) - p;
    let push_len = push.length();
    let gradient = if push_len > EPS {
        joint_pivot.matrix3.transpose() * (push / push_len)
    } else {
        Vec3::ZERO
    };
    let tangent = gradient - dir * dir.dot(gradient);
    let tangent_len = tangent.length();
    let has_gradient = tangent_len > EPS;
    let basis = if has_gradient {
        tangent / tangent_len
    } else {
        perpendicular(dir)
    };
    let cross = dir
        .cross(basis)
        .try_normalize()
        .unwrap_or_else(|| perpendicular(basis));
    let has_cone = max_angle < PI - 1e-4;
    let in_cone = |d: Vec3| !has_cone || unit_angle_between(d, rest_dir) <= max_angle + 1e-6;

    let mut best_dir = dir;
    let mut best_clear = c0;
    let mut best_in_cone = in_cone(dir);
    let mut best_align = dir.dot(tip_dir);

    let initial_hi = if has_gradient {
        (push_len / (length * tangent_len).max(EPS)).clamp(0.001, 0.25)
    } else {
        0.125
    };

    for (idx, axis) in [basis, cross, -basis, -cross].into_iter().enumerate() {
        let at = |theta: f32| -> Vec3 {
            let (s, c) = theta.sin_cos();
            (dir * c + axis * s).normalize()
        };
        let mut lo = 0.0_f32;
        let mut hi = initial_hi;
        let mut axis_best_dir = dir;
        let mut axis_best_clear = c0;
        let mut found_clear = false;
        loop {
            let trial = at(hi);
            let c = clearance(trial);
            if c >= -1e-6 {
                let target = c.min(0.0);
                for _ in 0..17 {
                    let mid = 0.5 * (lo + hi);
                    if clearance(at(mid)) >= target {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                axis_best_dir = at(hi);
                axis_best_clear = clearance(axis_best_dir);
                found_clear = true;
                break;
            }
            if c > axis_best_clear {
                axis_best_clear = c;
                axis_best_dir = trial;
            }
            if hi >= PI {
                break;
            }
            lo = hi;
            hi = (hi + hi.min(0.25)).min(PI);
        }
        if has_gradient && idx == 0 && found_clear {
            return axis_best_dir;
        }
        let cand_in_cone = in_cone(axis_best_dir);
        let cand_align = axis_best_dir.dot(tip_dir);
        let cand_ok = axis_best_clear >= -1e-6;
        let best_ok = best_clear >= -1e-6;
        let better = if cand_ok && !best_ok {
            true
        } else if !cand_ok && best_ok {
            false
        } else if cand_ok {
            (cand_in_cone && !best_in_cone)
                || (cand_in_cone == best_in_cone && cand_align > best_align + 1e-7)
        } else {
            axis_best_clear > best_clear + 1e-7
        };
        if better {
            best_dir = axis_best_dir;
            best_clear = axis_best_clear;
            best_in_cone = cand_in_cone;
            best_align = cand_align;
        }
    }
    best_dir
}

/// Escapes a stalled/collinear multi-collider fixed point by searching all four orthogonal
/// tangent great-circle directions on the length sphere against combined clearance.
#[allow(clippy::too_many_arguments)]
fn escape_stalled_direction(
    dir: Vec3,
    tip_dir: Vec3,
    rest_dir: Vec3,
    max_angle: f32,
    joint_pivot: Affine3A,
    length: f32,
    hit_radius: f32,
    colliders: &[ResolvedCollider],
) -> Vec3 {
    let has_cone = max_angle < PI - 1e-4;
    let eval = |d: Vec3| -> (Vec3, f32) {
        let clamped = if has_cone {
            clamp_to_cone(d, rest_dir, max_angle)
        } else {
            d
        };
        let p = joint_pivot.transform_point3(clamped * length);
        (clamped, min_collider_clearance(p, hit_radius, colliders))
    };
    let (mut best_dir, mut best_clear) = eval(dir);
    let mut best_align = best_dir.dot(tip_dir);
    let u = perpendicular(dir);
    let v = dir
        .cross(u)
        .try_normalize()
        .unwrap_or_else(|| perpendicular(u));
    for axis in [u, v, -u, -v] {
        let at = |theta: f32| -> Vec3 {
            let (s, c) = theta.sin_cos();
            (dir * c + axis * s).normalize()
        };
        let mut lo = 0.0_f32;
        let mut hi = 0.125_f32;
        loop {
            let (trial, c) = eval(at(hi));
            if c >= -1e-6 {
                let target = c.min(0.0);
                for _ in 0..17 {
                    let mid = 0.5 * (lo + hi);
                    if eval(at(mid)).1 >= target {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                let (refined, rc) = eval(at(hi));
                let ralign = refined.dot(tip_dir);
                if is_better_candidate(rc, ralign, best_clear, best_align) {
                    best_dir = refined;
                    best_clear = rc;
                    best_align = ralign;
                }
                break;
            }
            let align = trial.dot(tip_dir);
            if is_better_candidate(c, align, best_clear, best_align) {
                best_dir = trial;
                best_clear = c;
                best_align = align;
            }
            if hi >= PI {
                break;
            }
            lo = hi;
            hi = (hi + hi.min(0.25)).min(PI);
        }
    }
    best_dir
}

/// Resolves tip direction into the feasible intersection of the bone cone limit and
/// resolved external sphere/capsule/plane contacts around the link's actual pivot
/// `joint_pivot`.
pub(super) fn enforce_cone_and_contact(
    tip_dir: Vec3,
    rest_dir: Vec3,
    max_angle: f32,
    joint_pivot: Affine3A,
    length: f32,
    hit_radius: f32,
    colliders: &[ResolvedCollider],
) -> Vec3 {
    if max_angle <= 1e-6 {
        return rest_dir;
    }
    let has_cone = max_angle < PI - 1e-4;
    let min_clearance = |d: Vec3| -> f32 {
        if colliders.is_empty() {
            return f32::INFINITY;
        }
        let p = joint_pivot.transform_point3(d * length);
        min_collider_clearance(p, hit_radius, colliders)
    };

    let in_cone = !has_cone || unit_angle_between(tip_dir, rest_dir) <= max_angle + 1e-6;
    if in_cone && min_clearance(tip_dir) >= -1e-6 {
        return tip_dir;
    }

    // Start from the closest in-cone direction to `tip_dir`. If it is already clear of all
    // colliders, it is the globally optimal feasible direction.
    let start = clamp_to_cone(tip_dir, rest_dir, max_angle);
    if colliders.is_empty() {
        return start;
    }
    let mut best_dir = start;
    let mut best_clear = min_clearance(start);
    let mut best_align = start.dot(tip_dir);
    if best_clear >= -1e-6 {
        return start;
    }

    // Phase 1: Alternating length-sphere contact projections (exact tangent-angle bisection
    // per collider + cone projection), tracking the best in-cone interior candidate.
    let mut cur = start;
    for _ in 0..32 {
        let prev = cur;
        for collider in colliders {
            cur = lock_single_collider(
                cur,
                tip_dir,
                rest_dir,
                max_angle,
                joint_pivot,
                length,
                hit_radius,
                collider,
            );
        }
        if has_cone {
            cur = clamp_to_cone(cur, rest_dir, max_angle);
        }
        let c = min_clearance(cur);
        let align = cur.dot(tip_dir);
        if is_better_candidate(c, align, best_clear, best_align) {
            best_dir = cur;
            best_clear = c;
            best_align = align;
        }
        if c >= -1e-6 {
            break;
        }
        if (cur - prev).length_squared() <= 1e-12 {
            let escaped = escape_stalled_direction(
                cur,
                tip_dir,
                rest_dir,
                max_angle,
                joint_pivot,
                length,
                hit_radius,
                colliders,
            );
            let ec = min_clearance(escaped);
            let ealign = escaped.dot(tip_dir);
            if is_better_candidate(ec, ealign, best_clear, best_align) {
                best_dir = escaped;
                best_clear = ec;
                best_align = ealign;
            }
            break;
        }
    }

    if !has_cone {
        return best_dir;
    }

    // Phase 2: Global cone-rim search (64 coarse samples + 16-step local ternary refinement).
    // Never overwrite a strictly better interior solution with a worse cone-rim direction.
    let (sin_lim, cos_lim) = max_angle.sin_cos();
    let u = perpendicular(rest_dir);
    let v = rest_dir.cross(u).normalize();
    let rim_dir = |theta: f32| -> Vec3 {
        let (s, c) = theta.sin_cos();
        (rest_dir * cos_lim + (u * c + v * s) * sin_lim).normalize()
    };
    let mut rim_best_dir = rim_dir(0.0);
    let mut rim_best_clear = f32::NEG_INFINITY;
    let mut rim_best_align = f32::NEG_INFINITY;
    let mut rim_best_angle = 0.0_f32;
    const SAMPLES: usize = 64;
    for i in 0..SAMPLES {
        let theta = TAU * (i as f32) / (SAMPLES as f32);
        let d = rim_dir(theta);
        let c = min_clearance(d);
        let align = d.dot(tip_dir);
        if is_better_candidate(c, align, rim_best_clear, rim_best_align) {
            rim_best_clear = c;
            rim_best_align = align;
            rim_best_dir = d;
            rim_best_angle = theta;
        }
    }
    let mut step = TAU / (SAMPLES as f32);
    let mut center_angle = rim_best_angle;
    for _ in 0..16 {
        let mut improved = false;
        for delta in [-step * 0.5, step * 0.5] {
            let theta = center_angle + delta;
            let d = rim_dir(theta);
            let c = min_clearance(d);
            let align = d.dot(tip_dir);
            if is_better_candidate(c, align, rim_best_clear, rim_best_align) {
                rim_best_clear = c;
                rim_best_align = align;
                rim_best_dir = d;
                center_angle = theta;
                improved = true;
            }
        }
        if !improved {
            step *= 0.5;
        }
    }
    if is_better_candidate(rim_best_clear, rim_best_align, best_clear, best_align) {
        best_dir = rim_best_dir;
    }
    best_dir
}
