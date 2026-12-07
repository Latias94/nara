use glam::{DQuat, DVec3};

use super::curve::{ARC_STEPS, Curve, Segment, grid_t};

const MAX_FRAME_SUBDIVISIONS: u32 = 12;
const MIN_CHORD_FRACTION: f64 = 0.9;
const MIN_TANGENT_DOT: f64 = 0.98;

#[derive(Debug, Clone)]
pub(super) struct TransportFrames {
    samples: Vec<Vec<FrameSample>>,
    closure_twist: f64,
}

#[derive(Debug, Clone, Copy)]
struct FrameSample {
    u: f64,
    tangent: DVec3,
    normal: DVec3,
    reflect_from_previous: bool,
}

#[derive(Clone, Copy)]
pub(super) struct FramePoint {
    pub(super) position: DVec3,
    pub(super) tangent: DVec3,
}

impl TransportFrames {
    pub(super) fn new(curve: &Curve, up_hint: Option<DVec3>) -> Self {
        let start_tangent = curve.segments[0].cubic.tangent(0.0);
        let seed = projected_normal(start_tangent, up_hint.unwrap_or(DVec3::Y));
        let mut tangent = start_tangent;
        let mut normal = seed;
        let samples = curve
            .segments
            .iter()
            .map(|segment| {
                let mut samples = Vec::with_capacity(ARC_STEPS + 1);
                let next_tangent = segment.cubic.tangent(0.0);
                samples.push(FrameSample {
                    u: 0.0,
                    tangent: next_tangent,
                    normal: transport(tangent, next_tangent, DVec3::ZERO, normal),
                    reflect_from_previous: false,
                });
                for index in 1..=ARC_STEPS {
                    append_span(segment, grid_t(index), MAX_FRAME_SUBDIVISIONS, &mut samples);
                }
                let last = samples
                    .last()
                    .expect("frame table includes the segment end");
                tangent = last.tangent;
                normal = last.normal;
                samples
            })
            .collect();
        let closure_twist = if curve.closed {
            let seam = transport(tangent, start_tangent, DVec3::ZERO, normal);
            start_tangent.dot(seam.cross(seed)).atan2(seam.dot(seed))
        } else {
            0.0
        };
        Self {
            samples,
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
        let samples = &self.samples[segment];
        let next = samples.partition_point(|sample| sample.u <= local);
        let previous = samples[next - 1];
        let mut normal = previous.normal;
        if local != previous.u {
            let chord = if samples[next].reflect_from_previous {
                cubic.chord(previous.u, local)
            } else {
                DVec3::ZERO
            };
            normal = transport(previous.tangent, current.tangent, chord, normal);
        }
        if self.closure_twist != 0.0 {
            let twist = self.closure_twist * curve.arc_fraction(segment, local);
            normal = DQuat::from_axis_angle(current.tangent, twist) * normal;
        }
        (current, normal)
    }
}

fn append_span(segment: &Segment, end: f64, depth: u32, samples: &mut Vec<FrameSample>) {
    let from = *samples.last().expect("frame table includes the span start");
    let tangent = segment.cubic.tangent(end);
    let chord = segment.cubic.chord(from.u, end);
    let well_conditioned = from.tangent.dot(tangent) >= MIN_TANGENT_DOT
        && chord.length() >= MIN_CHORD_FRACTION * segment.arc_length(from.u, end);
    if !well_conditioned && depth > 0 {
        append_span(segment, from.u.midpoint(end), depth - 1, samples);
        append_span(segment, end, depth - 1, samples);
    } else {
        // At the depth limit, a near-return or cusp uses tangent-only transport throughout.
        let chord = if well_conditioned { chord } else { DVec3::ZERO };
        samples.push(FrameSample {
            u: end,
            tangent,
            normal: transport(from.tangent, tangent, chord, from.normal),
            reflect_from_previous: well_conditioned,
        });
    }
}

fn transport(from: DVec3, to: DVec3, chord: DVec3, normal: DVec3) -> DVec3 {
    // Wang et al. (2008), double reflection across the chord plane and tangent-difference plane.
    if let Some(chord) = chord.try_normalize() {
        let reflected_normal = reflect(normal, chord);
        let reflected_tangent = reflect(from, chord);
        let correction = to - reflected_tangent;
        if correction.length_squared() > 1.0e-20 {
            return projected_normal(to, reflect(reflected_normal, correction.normalize()));
        }
    }
    // At a join or a coincident chord, rotate around the shortest tangent arc. An exact
    // reversal has no preferred axis, so preserve the existing normal as the U-turn axis.
    let axis = from.cross(to);
    let sine = axis.length();
    let transported = if sine > 1.0e-10 {
        let angle = sine.atan2(from.dot(to));
        DQuat::from_axis_angle(axis / sine, angle) * normal
    } else {
        normal
    };
    projected_normal(to, transported)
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
