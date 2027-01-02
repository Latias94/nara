use super::*;
use std::f32::consts::{PI, TAU};

pub(super) fn wrap(angle: f32) -> f32 {
    if angle.abs() <= PI {
        angle
    } else {
        (angle + PI).rem_euclid(TAU) - PI
    }
}

fn clamp(angle: f32, limit: Option<AngleLimit2d>) -> f32 {
    let Some(AngleLimit2d { min, max }) = limit else {
        return angle;
    };
    if !min.is_finite() || !max.is_finite() {
        return angle;
    }
    wrap(angle).clamp(min.min(max).clamp(-PI, PI), min.max(max).clamp(-PI, PI))
}

fn two_bone(chain: &Chain, target: Vec2, solver: &TwoBoneIk2d) -> Option<[f32; 2]> {
    if !solver.soften.is_finite() {
        return None;
    }
    let [upper, lower] = chain.links.as_slice() else {
        return None;
    };
    let a = upper.axis.as_dvec2().length();
    let b = lower
        .vector(upper.advance(Affine2::IDENTITY, 0.), lower.angle)
        .as_dvec2()
        .length();
    if a <= 1e-7 || b <= 1e-7 || !b.is_finite() {
        return None;
    }
    let inner = (a - b).abs();
    let outer = a + b;
    let mut d = target.as_dvec2().length().max(inner);
    let zone = f64::from(solver.soften.clamp(0., 1.)) * (outer - inner);
    let start = outer - zone;
    if zone > 0. && d > start {
        d = outer - zone * (-(d - start) / zone).exp();
    }
    d = d.min(outer);
    let sign = match solver.bend {
        BendDirection2d::CounterClockwise => 1.,
        BendDirection2d::Clockwise => -1.,
    } * chain.parent.matrix2.determinant().signum();
    let direction = target
        .try_normalize()
        .unwrap_or_else(|| upper.vector(Affine2::IDENTITY, upper.angle).normalize());
    let offset = if d == 0. {
        0.
    } else {
        ((a * a + d * d - b * b) / (2. * a * d))
            .clamp(-1., 1.)
            .acos() as f32
    };
    let bend = ((d * d - a * a - b * b) / (2. * a * b))
        .clamp(-1., 1.)
        .acos() as f32;
    let first = Vec2::from_angle(-sign * offset).rotate(direction);
    let second = Vec2::from_angle(sign * bend).rotate(first);
    let root = upper.aim(Affine2::IDENTITY, first);
    let mid = lower.aim(upper.advance(Affine2::IDENTITY, root), second);
    Some([clamp(root, solver.root_limit), clamp(mid, solver.mid_limit)])
}

fn fabrik<'a>(
    chain: &Chain,
    target: Vec2,
    solver: &FabrikIk2d,
    storage: &'a mut [f32],
) -> Option<&'a [f32]> {
    if !solver.tolerance.is_finite() {
        return None;
    }
    let n = chain.links.len();
    let mut points = [Vec2::ZERO; super::chain::MAX_JOINTS + 1];
    let p = points.get_mut(..=n)?;
    let mut sizes = [0.; super::chain::MAX_JOINTS];
    let lengths = sizes.get_mut(..n)?;
    let mut basis = Affine2::IDENTITY;
    for (i, link) in chain.links.iter().enumerate() {
        let v = link.vector(basis, link.angle);
        v.try_normalize()?;
        lengths[i] = v.length();
        p[i + 1] = p[i] + v;
        basis = link.advance(basis, link.angle);
    }
    let reach = lengths.iter().sum::<f32>();
    if !reach.is_finite() || reach <= 0. {
        return None;
    }
    let straight = target.length() >= reach;
    let axis = target.try_normalize().unwrap_or_else(|| p[1].normalize());
    // Collinear poses can be stationary, and convergence slows near full
    // extension. Seed an arc whose equal-length chord sum matches the reach
    // ratio. The passes below restore each actual length and enforce limits.
    let ratio = target.length() / reach;
    if n > 1
        && !straight
        && (ratio > 0.9 || p.iter().all(|v| v.perp_dot(axis).abs() < 1e-5 * reach))
    {
        let count = n as f32;
        let (mut low, mut high) = (0., PI / count);
        for _ in 0..18 {
            let half = (low + high) * 0.5;
            if (count * half).sin() > ratio * count * half.sin() {
                low = half;
            } else {
                high = half;
            }
        }
        let side = if p[n / 2].perp_dot(axis) > 0. {
            -1.
        } else {
            1.
        };
        for (i, &length) in lengths.iter().enumerate() {
            let angle = side * high * (count - 1. - 2. * i as f32);
            p[i + 1] = p[i] + Vec2::from_angle(angle).rotate(axis) * length;
        }
    }
    let angles = storage.get_mut(..n)?;
    for _ in 0..solver.iterations.clamp(1, 64) {
        if !straight {
            p[n] = target;
            for i in (0..n).rev() {
                let dir = (p[i] - p[i + 1]).try_normalize().unwrap_or(-axis);
                p[i] = p[i + 1] + dir * lengths[i];
            }
        }
        p[0] = Vec2::ZERO;
        basis = Affine2::IDENTITY;
        let mut previous = axis;
        for (i, link) in chain.links.iter().enumerate() {
            let end = if straight { target } else { p[i + 1] };
            let mut dir = (end - p[i]).try_normalize().unwrap_or(axis);
            let limit = solver.joint_limits.get(i).copied().flatten();
            if i == 0 {
                angles[i] = clamp(link.aim(basis, dir), limit);
                dir = link.vector(basis, angles[i]).try_normalize()?;
            } else {
                if limit.is_some() {
                    dir =
                        Vec2::from_angle(clamp(chain::turn(previous, dir), limit)).rotate(previous);
                }
                angles[i] = link.aim(basis, dir);
            }
            p[i + 1] = p[i] + dir * lengths[i];
            basis = link.advance(basis, angles[i]);
            previous = dir;
        }
        if straight || p[n].distance(target) <= solver.tolerance.max(0.) {
            break;
        }
    }
    Some(angles)
}

type Owner = (usize, (nara_scene_data::EntityOrderKey, Entity), bool);
pub(super) fn solve(
    world: &mut World,
    two: &mut QueryState<(Entity, &TwoBoneIk2d)>,
    multi: &mut QueryState<(Entity, &FabrikIk2d)>,
    mut owners: nara_ecs::Local<Vec<Owner>>,
    mut path: nara_ecs::Local<Vec<Entity>>,
    mut chain: nara_ecs::Local<Chain>,
) {
    let _fp = verim::fp_guard::DeterministicFpGuard::enter();
    owners.clear();
    let mut push = |owner, root: PoseEntity2d, is_multi| {
        if let Some(root) = root.resolve(world, owner)
            && hierarchy_into(world, root, &mut path)
        {
            owners.push((path.len(), crate::animation_order(world, owner), is_multi));
        }
    };
    for (owner, s) in two.iter(world) {
        if s.enabled && s.weight > 0. {
            push(owner, s.root, false);
        }
    }
    for (owner, s) in multi.iter(world) {
        if s.enabled
            && s.weight > 0.
            && let Some(&root) = s.joints.first()
        {
            push(owner, root, true);
        }
    }
    owners.sort_unstable();
    world.resource_scope(|world, mut cache: Mut<PoseCache>| {
        for (_, (_, owner), is_multi) in owners.drain(..) {
            if is_multi {
                if let Some(s) = world.get::<FabrikIk2d>(owner)
                    && chain.resolve_into(world, owner, &s.joints, 0.).is_some()
                    && let Some(target) = chain.target_into(world, owner, s.target, &mut path)
                    && let Some(angles) =
                        fabrik(&chain, target, s, &mut [0.; super::chain::MAX_JOINTS])
                {
                    cache.apply(world, &chain, angles, s.weight);
                }
            } else if let Some(s) = world.get::<TwoBoneIk2d>(owner)
                && chain
                    .resolve_into(world, owner, &[s.root, s.mid, s.tip], 0.)
                    .is_some()
                && let Some(target) = chain.target_into(world, owner, s.target, &mut path)
                && let Some(angles) = two_bone(&chain, target, s)
            {
                cache.apply(world, &chain, &angles, s.weight);
            }
        }
    });
}
