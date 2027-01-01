use super::*;
use nara_physics::prefer_contact;
mod events;
mod geometry;
mod lifecycle;
mod overlap;
mod publish;
mod query;
mod telemetry;
#[cfg(test)]
mod tests;

use geometry::reverse_query;

pub(super) type OverlapMap =
    HashMap<(Entity, Entity), (ContactPair<Vec3>, Vec<(ShapeId, ShapeId)>)>;
type Pair = (Entity, Entity);
type PairGeometry = (Vec3, Vec3, f32, Vec<(ShapeId, ShapeId)>);
#[derive(Default)]
pub(super) struct ContactScratch {
    pub(super) retiring: EntityHashSet,
    pub(super) old_motion: EntityHashMap<RigidBodyMode>,
    manifold_geom: Vec<ManifoldSample>,
    by_shape: HashMap<(ShapeId, ShapeId), ShapeTelemetry>,
    ordered_shapes: Vec<ShapeTelemetry>,
    telemetry: HashMap<Pair, PairTelemetry3d>,
    active_forces: Vec<(Pair, PairTelemetry3d)>,
    ordered_kin: Vec<Pair>,
    ended_kin: Vec<ContactPair<Vec3>>,
}
struct ShapeTelemetry {
    pair: Pair,
    parts: (u32, u32),
    data: PairTelemetry3d,
}

struct ManifoldSample {
    pair: Pair,
    shapes: (ShapeId, ShapeId),
    normal: Vec3,
    best_point: Vec3,
    deepest_point: Vec3,
    best_pen: f32,
    m_max_n: f32,
    m_total_n: f32,
    m_total_t: f32,
}

#[derive(Clone, Copy, Default)]
struct PairTelemetry3d {
    best_point: Vec3,
    best_normal: Vec3,
    deepest: Option<(Vec3, Vec3, f32)>,
    /// Sum of full-step normal impulses across active manifolds.
    total_n: f32,
    /// Strongest single contact point normal impulse over the step.
    max_n: f32,
    /// Vector sum of full-step normal impulses.
    vec_n: Vec3,
    /// Peak single-substep normal impulse reported by `ContactEventKind::Hit`.
    hit_peak_n: f32,
    /// Sum of last-substep friction vector magnitudes across manifolds.
    total_t: f32,
}
