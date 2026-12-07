use glam::{DQuat, DVec3};

use super::curve::{ARC_STEPS, Curve, grid_t};

#[derive(Debug, Clone)]
pub(super) struct TransportFrames {
    normals: Vec<[DVec3; ARC_STEPS + 1]>,
    closure_twist: f64,
}

#[derive(Clone, Copy)]
pub(super) struct FramePoint {
    pub(super) position: DVec3,
    pub(super) tangent: DVec3,
}

impl TransportFrames {
    pub(super) fn new(curve: &Curve, up_hint: Option<DVec3>) -> Self {
        let first = curve.segments[0].cubic;
        let start = FramePoint {
            position: first.points[0],
            tangent: first.tangent(0.0),
        };
        let seed = projected_normal(start.tangent, up_hint.unwrap_or(DVec3::Y));
        let mut previous = start;
        let mut normal = seed;
        let normals = curve
            .segments
            .iter()
            .map(|segment| {
                std::array::from_fn(|index| {
                    let t = grid_t(index);
                    let current = FramePoint {
                        position: segment.cubic.position(t),
                        tangent: segment.cubic.tangent(t),
                    };
                    normal = transport(previous, current, normal);
                    previous = current;
                    normal
                })
            })
            .collect();
        let closure_twist = if curve.closed {
            let seam = transport(previous, start, normal);
            start.tangent.dot(seam.cross(seed)).atan2(seam.dot(seed))
        } else {
            0.0
        };
        Self {
            normals,
            closure_twist,
        }
    }

    pub(super) fn sample(&self, curve: &Curve, t: f32) -> (FramePoint, DVec3) {
        let (segment, local) = curve.split_parameter(t);
        let cubic = curve.segments[segment].cubic;
        let current = FramePoint {
            position: cubic.position(local),
            tangent: cubic.tangent(local),
        };
        let step = (local * ARC_STEPS as f64) as usize;
        let grid = grid_t(step);
        let mut normal = self.normals[segment][step];
        if local != grid {
            let previous = FramePoint {
                position: cubic.position(grid),
                tangent: cubic.tangent(grid),
            };
            normal = transport(previous, current, normal);
        }
        if self.closure_twist != 0.0 {
            let twist = self.closure_twist * curve.arc_fraction(segment, local);
            normal = DQuat::from_axis_angle(current.tangent, twist) * normal;
        }
        (current, normal)
    }
}

fn transport(from: FramePoint, to: FramePoint, normal: DVec3) -> DVec3 {
    // Wang et al. (2008), double reflection across the chord plane and tangent-difference plane.
    if let Some(chord) = (to.position - from.position).try_normalize() {
        let reflected_normal = reflect(normal, chord);
        let reflected_tangent = reflect(from.tangent, chord);
        let correction = to.tangent - reflected_tangent;
        if correction.length_squared() > 1.0e-20 {
            return projected_normal(
                to.tangent,
                reflect(reflected_normal, correction.normalize()),
            );
        }
    }
    // At a join or a coincident chord, rotate around the shortest tangent arc. An exact
    // reversal has no preferred axis, so preserve the existing normal as the U-turn axis.
    let axis = from.tangent.cross(to.tangent);
    let sine = axis.length();
    let transported = if sine > 1.0e-10 {
        let angle = sine.atan2(from.tangent.dot(to.tangent));
        DQuat::from_axis_angle(axis / sine, angle) * normal
    } else {
        normal
    };
    projected_normal(to.tangent, transported)
}

fn reflect(vector: DVec3, across: DVec3) -> DVec3 {
    vector - (2.0 * vector.dot(across)) * across
}

fn projected_normal(tangent: DVec3, hint: DVec3) -> DVec3 {
    let perpendicular = tangent.cross(hint);
    if perpendicular.length_squared() > hint.length_squared() * 1.0e-24 {
        perpendicular.normalize().cross(tangent)
    } else {
        tangent.any_orthonormal_vector()
    }
}
